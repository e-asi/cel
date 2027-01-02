//! C1M Erlang-on-Cel process & `behaviour(gen_server)` type specialization and lowering.
//!
//! Operates in two substeps around `callables::prepare` and `monomorphize::specialize`:
//! 1. `pre_prepare`: injects concrete nominal types (`__cel_proc_Pid`, `__cel_proc_MonitorRef`,
//!    `__cel_proc_TimerRef`, `Timeout`, `ExitReason`, `ProcessInfo`), enforces static `Pid<M>`
//!    annotations, normalizes `spawn` / `spawn_link` / `spawn_monitor` entries to `Fn<void>`,
//!    and synthesizes `__cel_proc_run_spawned(entry: Fn<void>)`.
//! 2. `post_specialize`: consumes `__cel_gs_reply_meta__*` type witnesses, validates request-reply
//!    types on `gen_server:call` / `handle_call` / `bind_from`, infers concrete per-arm message
//!    types `M_i` for `receive ... after`, lowers zero-cost inline intrinsics (`PROC_TIMEOUT_MS`,
//!    `PROC_MARK_REF`, `PROC_PID_TO_U64`, `PROC_U64_TO_PID`, `PROC_GS_BIND_FROM`), and emits
//!    concrete `is_async` effect signatures for `cel-nested-vm::proc_engine`.

use std::collections::{BTreeMap, HashMap, HashSet};
use sha2::{Digest, Sha256};
use celc_parser::{
    list_patterns, proc_syntax as ps, tuple_field, EnumDecl, EnumVariant, Expr,
    Function, Item, MatchArm, Parameter, Pattern, Program, Statement, StructDecl, Type, TypeDecl,
    TUPLE_TYPE, VOID_TYPE,
};
use crate::local_actor::REF_TYPE;
use crate::CodegenError;

type Result<T> = std::result::Result<T, CodegenError>;

pub const PROC_TIMEOUT_TYPE: &str = "__cel_proc_Timeout";
pub const PROC_EXIT_REASON_TYPE: &str = "__cel_proc_ExitReason";
pub const PROC_INFO_TYPE: &str = "__cel_proc_ProcessInfo";

pub const RUN_SPAWNED_ENTRY: &str = "__cel_spawned_entry";
pub const SEND_SPEC_PREFIX: &str = "__cel_proc_send__";
pub const SEND_AFTER_SPEC_PREFIX: &str = "__cel_proc_send_after__";
pub const RECV_TRY_PEEK_SPEC_PREFIX: &str = "__cel_proc_recv_try_peek__";
pub const RECV_TAKE_SPEC_PREFIX: &str = "__cel_proc_recv_take__";
pub const RECV_WAIT_TAKE_SPEC_PREFIX: &str = "__cel_proc_recv_wait_take__";
pub const RECV_WAIT_TAKE_OPT_SPEC_PREFIX: &str = "__cel_proc_recv_wait_take_opt__";
pub const GS_CALL_SPEC_PREFIX: &str = "__cel_proc_gs_call__";
pub const GS_CAST_SPEC_PREFIX: &str = "__cel_proc_gs_cast__";
pub const GS_STAGE_REPLY_SPEC_PREFIX: &str = "__cel_proc_gs_stage_reply__";
pub const GS_REPLY_TO_SPEC_PREFIX: &str = "__cel_proc_gs_reply_to__";
pub const GS_TAKE_CALL_SPEC_PREFIX: &str = "__cel_proc_gs_take_call__";
pub const GS_TAKE_CAST_SPEC_PREFIX: &str = "__cel_proc_gs_take_cast__";
pub const GS_TAKE_INFO_TERM_SPEC_PREFIX: &str = "__cel_proc_gs_take_info_term__";
pub const GS_TAKE_INFO_TYPED_SPEC_PREFIX: &str = "__cel_proc_gs_take_info_typed__";

pub const E_AMBIGUOUS_RECV_TYPE: &str = "E_AMBIGUOUS_RECV_TYPE";
pub const W_PERF_PIN_HEAP_SCAN: &str = "W_PERF_PIN_HEAP_SCAN";

std::thread_local! {
    static PROC_LOWER_WARNINGS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

pub fn last_proc_lower_warnings() -> Vec<String> {
    PROC_LOWER_WARNINGS.with(|w| w.borrow().clone())
}

pub fn take_proc_lower_warnings() -> Vec<String> {
    PROC_LOWER_WARNINGS.with(|w| std::mem::take(&mut *w.borrow_mut()))
}

fn push_proc_lower_warning(msg: String) {
    PROC_LOWER_WARNINGS.with(|w| {
        let mut list = w.borrow_mut();
        if !list.contains(&msg) {
            list.push(msg);
        }
    });
}

fn fail<T>(msg: impl Into<String>) -> Result<T> {
    Err(CodegenError(msg.into()))
}

fn tuple_arity(field: &str) -> Option<usize> {
    let rest = field.strip_prefix("__cel_tuple_field_")?;
    let (arity_str, idx_str) = rest.split_once('_')?;
    let arity = arity_str.parse::<usize>().ok()?;
    let idx = idx_str.parse::<usize>().ok()?;
    (arity > 0 && idx < arity).then_some(arity)
}

fn plain(name: &str) -> Type {
    Type {
        name: name.into(),
        arguments: Vec::new(),
    }
}

fn mk_call(name: &str, arguments: Vec<Expr>) -> Expr {
    Expr::Call {
        callee: Box::new(Expr::Variable(name.into())),
        arguments,
    }
}

fn async_sig(name: String, params: Vec<Parameter>, output: Option<Type>) -> Function {
    let call = Expr::Unary {
        operator: "await".into(),
        operand: Box::new(Expr::Call {
            callee: Box::new(Expr::Variable(name.clone())),
            arguments: params
                .iter()
                .map(|p| Expr::Variable(p.name.clone()))
                .collect(),
        }),
    };
    let body = if output.is_some() {
        vec![Statement::Return(Some(call))]
    } else {
        vec![Statement::Expr(call)]
    };
    Function {
        name,
        type_params: Vec::new(),
        type_bounds: Vec::new(),
        where_clause: Vec::new(),
        is_async: true,
        public: false,
        message_id: None,
        params,
        output,
        body,
    }
}

fn type_key(ty: &Type) -> String {
    if ty.arguments.is_empty() {
        ty.name.clone()
    } else {
        format!(
            "{}<{}>",
            ty.name,
            ty.arguments
                .iter()
                .map(type_key)
                .collect::<Vec<_>>()
                .join(",")
        )
    }
}

fn type_hash(ty: &Type) -> String {
    let digest = Sha256::digest(type_key(ty).as_bytes());
    digest[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()
}

fn pair_hash(a: &Type, b: &Type) -> String {
    let s = format!("{}|{}", type_key(a), type_key(b));
    let digest = Sha256::digest(s.as_bytes());
    digest[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()
}

fn bare(expr: &Expr) -> &Expr {
    match expr {
        Expr::Group(inner) => bare(inner),
        other => other,
    }
}

fn is_legacy_actor_ref_str(a: &str, mut contains_actor: impl FnMut(&str) -> bool) -> bool {
    contains_actor(a)
        || a.split_once("::<")
            .is_some_and(|(base, _)| contains_actor(base))
        || a.starts_with("__cel_instance_")
}

fn is_legacy_actor_arg_str(expr: &Expr, actors: &HashSet<&str>) -> bool {
    match bare(expr) {
        Expr::Variable(a) => is_legacy_actor_ref_str(a, |s| actors.contains(s)),
        Expr::Call { callee, .. } => is_legacy_actor_arg_str(callee, actors),
        Expr::Typed { ty, expression } => {
            is_legacy_actor_ref_str(&ty.name, |s| actors.contains(s))
                || is_legacy_actor_arg_str(expression, actors)
        }
        _ => false,
    }
}

fn is_legacy_actor_arg_owned(expr: &Expr, actors: &HashSet<String>) -> bool {
    match bare(expr) {
        Expr::Variable(a) => is_legacy_actor_ref_str(a, |s| actors.contains(s)),
        Expr::Call { callee, .. } => is_legacy_actor_arg_owned(callee, actors),
        Expr::Typed { ty, expression } => {
            is_legacy_actor_ref_str(&ty.name, |s| actors.contains(s))
                || is_legacy_actor_arg_owned(expression, actors)
        }
        _ => false,
    }
}

fn type_mentions_proc(ty: &Type) -> bool {
    matches!(
        ty.name.as_str(),
        "Pid"
            | "TimerRef"
            | "Timeout"
            | "ExitReason"
            | "ProcessInfo"
            | ps::PROC_PID_TYPE
            | ps::PROC_MONITOR_REF_TYPE
            | ps::PROC_TIMER_REF_TYPE
            | PROC_TIMEOUT_TYPE
            | PROC_EXIT_REASON_TYPE
            | PROC_INFO_TYPE
    ) || (ty.name == "MonitorRef" && ty.arguments.is_empty())
        || ty.arguments.iter().any(type_mentions_proc)
}

/// Returns `true` if `program` uses any C1M process type, syntax, or intrinsic.
pub fn has_source_proc_ops(program: &Program) -> bool {
    let actors: HashSet<&str> = program
        .items
        .iter()
        .filter_map(|i| match i {
            Item::Actor(a) => Some(a.name.as_str()),
            _ => None,
        })
        .collect();

    if program.types.iter().any(|td| match td {
        TypeDecl::Struct(s) => {
            s.name == ps::PROC_PID_TYPE || s.fields.iter().any(|f| type_mentions_proc(&f.ty))
        }
        TypeDecl::Enum(e) => e
            .variants
            .iter()
            .any(|v| v.payload.as_ref().is_some_and(type_mentions_proc)),
    }) {
        return true;
    }
    if program
        .aliases
        .iter()
        .any(|a| type_mentions_proc(&a.target))
    {
        return true;
    }

    fn expr_has_proc(expr: &Expr, actors: &HashSet<&str>) -> bool {
        match expr {
            Expr::Typed { ty, expression } => {
                type_mentions_proc(ty) || expr_has_proc(expression, actors)
            }
            Expr::Variable(v) => {
                v.starts_with("ExitReason::") || v.starts_with("Timeout::") || ps::is_proc_intrinsic(v)
            }
            Expr::Call { callee, arguments } => {
                if let Some(name) = celc_parser::runtime_primitives::direct_callee(callee) {
                    if ps::is_proc_intrinsic(name)
                        || matches!(name, "spawn_link" | "spawn_monitor")
                        || (name == "self" && arguments.is_empty())
                        || (matches!(name, "trap_exit" | "whereis" | "link" | "unlink" | "monitor" | "unregister")
                            && arguments.len() == 1)
                        || (name == "demonitor"
                            && (arguments.len() == 1
                                || (arguments.len() == 2
                                    && !is_legacy_actor_arg_str(&arguments[1], actors))))
                        || (name == "register" && arguments.len() == 2)
                        || (name == "exit" && matches!(arguments.len(), 1 | 2))
                        || (name == "spawn"
                            && arguments.len() == 1
                            && !is_legacy_actor_arg_str(&arguments[0], actors))
                    {
                        return true;
                    }
                }
                expr_has_proc(callee, actors) || arguments.iter().any(|a| expr_has_proc(a, actors))
            }
            Expr::Try(t) => {
                t.body.iter().any(|s| stmt_has_proc(s, actors))
                    || t.of_matcher.as_ref().is_some_and(|(_, e)| expr_has_proc(e, actors))
                    || t.catch_matcher.as_ref().is_some_and(|(_, _, e)| expr_has_proc(e, actors))
                    || t.after_body.iter().any(|s| stmt_has_proc(s, actors))
            }
            Expr::Case { scrutinee, arms } => {
                expr_has_proc(scrutinee, actors)
                    || arms.iter().any(|arm| {
                        matches!(&arm.pattern, Pattern::Variant { name, .. } if name.starts_with("ExitReason::") || name.starts_with("Timeout::"))
                            || arm.body.iter().any(|s| stmt_has_proc(s, actors))
                    })
            }
            Expr::Unary { operand, .. }
            | Expr::Group(operand)
            | Expr::Field { base: operand, .. } => expr_has_proc(operand, actors),
            Expr::Binary { left, right, .. }
            | Expr::Index {
                base: left,
                index: right,
            } => expr_has_proc(left, actors) || expr_has_proc(right, actors),
            Expr::Record { name, fields } => {
                name == "ProcessInfo" || fields.iter().any(|(_, v)| expr_has_proc(v, actors))
            }
            Expr::Array(items) => items.iter().any(|e| expr_has_proc(e, actors)),
            Expr::Slice { base, start, end } => {
                expr_has_proc(base, actors)
                    || start
                        .iter()
                        .chain(end)
                        .any(|e| expr_has_proc(e, actors))
            }
            Expr::MapLiteral(_) | Expr::BinaryLiteral(_) | Expr::Comprehension { .. } => {
                celc_parser::comprehension::children(expr)
                    .into_iter()
                    .any(|e| expr_has_proc(e, actors))
            }
            _ => false,
        }
    }

    fn stmt_has_proc(stmt: &Statement, actors: &HashSet<&str>) -> bool {
        match stmt {
            Statement::Let { ty, value, .. } => {
                ty.as_ref().is_some_and(type_mentions_proc) || expr_has_proc(value, actors)
            }
            Statement::Expr(v) => expr_has_proc(v, actors),
            Statement::Return(v) => v.as_ref().is_some_and(|e| expr_has_proc(e, actors)),
            Statement::Block(b) => b.iter().any(|s| stmt_has_proc(s, actors)),
            Statement::If {
                condition,
                then_body,
                else_body,
            } => {
                expr_has_proc(condition, actors)
                    || then_body.iter().any(|s| stmt_has_proc(s, actors))
                    || else_body.iter().any(|s| stmt_has_proc(s, actors))
            }
            Statement::While { condition, body }
            | Statement::For {
                iterable: condition,
                body,
                ..
            } => expr_has_proc(condition, actors) || body.iter().any(|s| stmt_has_proc(s, actors)),
            Statement::Match { scrutinee, arms } => {
                expr_has_proc(scrutinee, actors)
                    || arms.iter().any(|arm| {
                        matches!(&arm.pattern, Pattern::Variant { name, .. } if name.starts_with("ExitReason::") || name.starts_with("Timeout::"))
                            || arm.body.iter().any(|s| stmt_has_proc(s, actors))
                    })
            }
            Statement::Break | Statement::Continue => false,
        }
    }

    let fn_uses = |f: &Function| {
        ps::is_gs_reply_meta(&f.name)
            || f.name == RUN_SPAWNED_ENTRY
            || f.params.iter().any(|p| type_mentions_proc(&p.ty))
            || f.output.as_ref().is_some_and(type_mentions_proc)
            || f.body.iter().any(|s| stmt_has_proc(s, &actors))
    };

    program.items.iter().any(|item| match item {
        Item::Function(f) => fn_uses(f),
        Item::Actor(a) => {
            a.params.iter().any(|p| type_mentions_proc(&p.ty))
                || a.state.iter().any(|s| type_mentions_proc(&s.ty))
                || a.handlers.iter().any(fn_uses)
        }
    }) || program
        .impls
        .iter()
        .any(|imp| type_mentions_proc(&imp.for_type) || imp.methods.iter().any(fn_uses))
}

/// Returns `true` after `local_actor::prepare` if the lowered program uses the C1M `cel-proc` runtime.
pub fn uses_proc_runtime(program: &Program) -> bool {
    program.items.iter().any(|item| match item {
        Item::Function(f) => f.name == RUN_SPAWNED_ENTRY || ps::is_proc_intrinsic(&f.name),
        Item::Actor(_) => false,
    }) || program.types.iter().any(|td| match td {
        TypeDecl::Struct(s) => s.name == ps::PROC_PID_TYPE,
        TypeDecl::Enum(_) => false,
    })
}

fn rewrite_proc_type(ty: &Type) -> Result<(Type, Option<Type>)> {
    if ty.name == "Pid" {
        return match ty.arguments.as_slice() {
            [] => Ok((plain(ps::PROC_PID_TYPE), None)),
            [msg_ty] => {
                let (mapped_msg, _) = rewrite_proc_type(msg_ty)?;
                Ok((plain(ps::PROC_PID_TYPE), Some(mapped_msg)))
            }
            _ => fail("Pid accepts at most one message type parameter `Pid<M>`"),
        };
    }
    if ty.name == "MonitorRef" && ty.arguments.is_empty() {
        return Ok((plain(ps::PROC_MONITOR_REF_TYPE), None));
    }
    if ty.name == "TimerRef" {
        if !ty.arguments.is_empty() {
            return fail("TimerRef takes no type arguments");
        }
        return Ok((plain(ps::PROC_TIMER_REF_TYPE), None));
    }
    if ty.name == "Timeout" {
        if !ty.arguments.is_empty() {
            return fail("Timeout takes no type arguments");
        }
        return Ok((plain(PROC_TIMEOUT_TYPE), None));
    }
    if ty.name == "ExitReason" {
        if !ty.arguments.is_empty() {
            return fail("ExitReason takes no type arguments");
        }
        return Ok((plain(PROC_EXIT_REASON_TYPE), None));
    }
    if ty.name == "ProcessInfo" {
        if !ty.arguments.is_empty() {
            return fail("ProcessInfo takes no type arguments");
        }
        return Ok((plain(PROC_INFO_TYPE), None));
    }
    let mut args = Vec::with_capacity(ty.arguments.len());
    for arg in &ty.arguments {
        args.push(rewrite_proc_type(arg)?.0);
    }
    Ok((
        Type {
            name: ty.name.clone(),
            arguments: args,
        },
        None,
    ))
}

fn rewrite_proc_ctor_name(name: &str) -> String {
    if let Some(rest) = name.strip_prefix("ExitReason::") {
        format!("{PROC_EXIT_REASON_TYPE}::{rest}")
    } else if let Some(rest) = name.strip_prefix("Timeout::") {
        format!("{PROC_TIMEOUT_TYPE}::{rest}")
    } else {
        name.to_owned()
    }
}

fn coerce_atom_or_reason_expr(expr: Expr) -> Expr {
    match &expr {
        Expr::Atom(a) => match a.as_str() {
            "normal" => Expr::Variable(format!("{PROC_EXIT_REASON_TYPE}::Normal")),
            "shutdown" => Expr::Variable(format!("{PROC_EXIT_REASON_TYPE}::Shutdown")),
            "kill" => Expr::Variable(format!("{PROC_EXIT_REASON_TYPE}::Kill")),
            "killed" => Expr::Variable(format!("{PROC_EXIT_REASON_TYPE}::Killed")),
            "mailbox_overflow" => Expr::Variable(format!("{PROC_EXIT_REASON_TYPE}::MailboxOverflow")),
            _ => mk_call(&format!("{PROC_EXIT_REASON_TYPE}::Custom"), vec![expr]),
        },
        Expr::Variable(v) if v.starts_with("ExitReason::") || v.starts_with("__cel_proc_ExitReason::") => Expr::Variable(rewrite_proc_ctor_name(v)),
        Expr::Call { callee, .. }
            if matches!(bare(callee), Expr::Variable(v) if v.starts_with("ExitReason::") || v.starts_with("__cel_proc_ExitReason::")) =>
        {
            expr
        }
        _ => expr,
    }
}

fn voidify_returns_only(stmts: &mut [Statement]) {
    for stmt in stmts.iter_mut() {
        match stmt {
            Statement::Return(val) => {
                if let Some(expr) = val.take() {
                    *stmt = Statement::Block(vec![Statement::Expr(expr), Statement::Return(None)]);
                }
            }
            Statement::Block(b) => voidify_returns_only(b),
            Statement::If {
                then_body,
                else_body,
                ..
            } => {
                voidify_returns_only(then_body);
                voidify_returns_only(else_body);
            }
            Statement::While { body, .. } | Statement::For { body, .. } => {
                voidify_returns_only(body);
            }
            Statement::Match { arms, .. } => {
                for arm in arms {
                    voidify_returns_only(&mut arm.body);
                }
            }
            Statement::Expr(Expr::Case { arms, .. }) => {
                for arm in arms {
                    voidify_returns_only(&mut arm.body);
                }
            }
            Statement::Expr(Expr::Try(t)) => {
                voidify_returns_only(&mut t.body);
                voidify_returns_only(&mut t.after_body);
            }
            _ => {}
        }
    }
}

fn voidify_body(stmts: &mut Vec<Statement>) {
    voidify_returns_only(stmts);
    if matches!(stmts.last(), Some(Statement::Expr(_))) {
        stmts.push(Statement::Return(None));
    }
}

/// Phase 1 (before `callables::prepare`, `local_actor::Rewrite`, and `monomorphize::specialize`).
pub fn pre_prepare(program: &mut Program) -> Result<()> {
    if !has_source_proc_ops(program) {
        return Ok(());
    }

    let actors: HashSet<String> = program
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Actor(a) => Some(a.name.clone()),
            _ => None,
        })
        .collect();

    // 1. Inject C1M nominal types if not already present.
    let existing_types: HashSet<String> = program
        .types
        .iter()
        .map(|td| match td {
            TypeDecl::Struct(s) => s.name.clone(),
            TypeDecl::Enum(e) => e.name.clone(),
        })
        .collect();

    for raw_struct in [
        ps::PROC_PID_TYPE,
        ps::PROC_MONITOR_REF_TYPE,
        ps::PROC_TIMER_REF_TYPE,
    ] {
        if !existing_types.contains(raw_struct) {
            program.types.push(TypeDecl::Struct(StructDecl {
                name: raw_struct.into(),
                type_params: Vec::new(),
                type_bounds: Vec::new(),
                where_clause: Vec::new(),
                public: true,
                fields: vec![Parameter {
                    name: "__cel_proc_raw".into(),
                    ty: plain("u64"),
                }],
            }));
        }
    }

    if !existing_types.contains(PROC_TIMEOUT_TYPE) {
        program.types.push(TypeDecl::Enum(EnumDecl {
            name: PROC_TIMEOUT_TYPE.into(),
            type_params: Vec::new(),
            type_bounds: Vec::new(),
            where_clause: Vec::new(),
            public: true,
            variants: vec![
                EnumVariant {
                    name: "Ms".into(),
                    payload: Some(plain("u64")),
                },
                EnumVariant {
                    name: "Infinity".into(),
                    payload: None,
                },
            ],
        }));
    }

    if !existing_types.contains(PROC_EXIT_REASON_TYPE) {
        program.types.push(TypeDecl::Enum(EnumDecl {
            name: PROC_EXIT_REASON_TYPE.into(),
            type_params: Vec::new(),
            type_bounds: Vec::new(),
            where_clause: Vec::new(),
            public: true,
            variants: vec![
                EnumVariant {
                    name: "Normal".into(),
                    payload: None,
                },
                EnumVariant {
                    name: "Shutdown".into(),
                    payload: None,
                },
                EnumVariant {
                    name: "Kill".into(),
                    payload: None,
                },
                EnumVariant {
                    name: "Killed".into(),
                    payload: None,
                },
                EnumVariant {
                    name: "MailboxOverflow".into(),
                    payload: None,
                },
                EnumVariant {
                    name: "Custom".into(),
                    payload: Some(plain("atom")),
                },
            ],
        }));
    }

    if !existing_types.contains(PROC_INFO_TYPE) {
        program.types.push(TypeDecl::Struct(StructDecl {
            name: PROC_INFO_TYPE.into(),
            type_params: Vec::new(),
            type_bounds: Vec::new(),
            where_clause: Vec::new(),
            public: true,
            fields: vec![
                Parameter {
                    name: "alive".into(),
                    ty: plain("bool"),
                },
                Parameter {
                    name: "mailbox_len".into(),
                    ty: plain("u64"),
                },
                Parameter {
                    name: "reductions".into(),
                    ty: plain("u64"),
                },
                Parameter {
                    name: "trap_exit".into(),
                    ty: plain("bool"),
                },
                Parameter {
                    name: "memory_bytes".into(),
                    ty: plain("u64"),
                },
            ],
        }));
    }

    // 2. Rewrite C1M types across declarations, aliases, traits, impls, and items.
    for td in &mut program.types {
        match td {
            TypeDecl::Struct(s) => {
                for f in &mut s.fields {
                    f.ty = rewrite_proc_type(&f.ty)?.0;
                }
            }
            TypeDecl::Enum(e) => {
                for v in &mut e.variants {
                    if let Some(p) = &mut v.payload {
                        *p = rewrite_proc_type(p)?.0;
                    }
                }
            }
        }
    }
    for alias in &mut program.aliases {
        alias.target = rewrite_proc_type(&alias.target)?.0;
    }
    for tr in &mut program.traits {
        for m in &mut tr.methods {
            for p in &mut m.function.params {
                p.ty = rewrite_proc_type(&p.ty)?.0;
            }
            if let Some(out) = &mut m.function.output {
                *out = rewrite_proc_type(out)?.0;
            }
        }
    }

    // Track functions passed to `spawn` / `spawn_link` / `spawn_monitor` via `fn_ref` so non-void
    // lambdas/functions are adapted to `Fn<void>`.
    let fn_outputs: HashMap<String, (Vec<Parameter>, Option<Type>)> = program
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Function(f) => Some((f.name.clone(), (f.params.clone(), f.output.clone()))),
            _ => None,
        })
        .collect();
    let mut lambdas_to_voidify: HashSet<String> = HashSet::new();
    let mut void_wrappers: Vec<Function> = Vec::new();
    let mut wrap_counter = 0usize;

    let mut pre_reply_by_variant: HashMap<(String, String), Type> = HashMap::new();
    for item in &program.items {
        if let Item::Function(f) = item {
            if ps::is_gs_reply_meta(&f.name) && f.params.len() >= 2 {
                let enum_name = f.params[0].ty.name.clone();
                let var_name = f.params[1].name.clone();
                let rty = f.output.clone().unwrap_or_else(|| f.params[1].ty.clone());
                if let Ok((mapped_rty, _)) = rewrite_proc_type(&rty) {
                    pre_reply_by_variant.insert((enum_name, var_name), mapped_rty);
                }
            }
        }
    }
    let from_struct_name: Option<String> = program.types.iter().find_map(|td| match td {
        TypeDecl::Struct(s) if s.name == "From" || s.name.ends_with("_10_gen_server_4_From") => {
            Some(s.name.clone())
        }
        _ => None,
    });

    struct PreCtx<'a> {
        actors: &'a HashSet<String>,
        fn_outputs: &'a HashMap<String, (Vec<Parameter>, Option<Type>)>,
        pre_reply_by_variant: &'a HashMap<(String, String), Type>,
        from_struct_name: Option<&'a str>,
        active_reply_ty: Option<(Type, Type)>,
        lambdas_to_voidify: &'a mut HashSet<String>,
        void_wrappers: &'a mut Vec<Function>,
        wrap_counter: &'a mut usize,
    }

    impl PreCtx<'_> {
        fn normalize_spawn_entry(&mut self, entry: Expr) -> Expr {
            if let Expr::Call {
                callee,
                mut arguments,
            } = entry
            {
                if matches!(bare(&callee), Expr::Variable(n) if n == "fn_ref")
                    && !arguments.is_empty()
                {
                    if let Expr::Variable(target_name) = bare(&arguments[0]).clone() {
                        if let Some((params, Some(_))) = self.fn_outputs.get(&target_name) {
                            if celc_parser::is_anonymous_name(&target_name) || target_name.contains("__cel_lambda_") {
                                self.lambdas_to_voidify.insert(target_name);
                                return Expr::Call { callee, arguments };
                            }
                            let id = *self.wrap_counter;
                            *self.wrap_counter += 1;
                            let wrap_name = format!("__cel_proc_void_entry_{id}");
                            let mapped_params: Vec<Parameter> = params
                                .iter()
                                .map(|p| Parameter {
                                    name: p.name.clone(),
                                    ty: rewrite_proc_type(&p.ty)
                                        .map(|x| x.0)
                                        .unwrap_or_else(|_| p.ty.clone()),
                                })
                                .collect();
                            let call_args: Vec<Expr> = mapped_params
                                .iter()
                                .map(|p| Expr::Variable(p.name.clone()))
                                .collect();
                            self.void_wrappers.push(Function {
                                name: wrap_name.clone(),
                                type_params: Vec::new(),
                                type_bounds: Vec::new(),
                                where_clause: Vec::new(),
                                is_async: false,
                                public: false,
                                message_id: None,
                                params: mapped_params,
                                output: None,
                                body: vec![
                                    Statement::Expr(mk_call(&target_name, call_args)),
                                    Statement::Return(None),
                                ],
                            });
                            arguments[0] = Expr::Variable(wrap_name);
                        }
                    }
                }
                return Expr::Call { callee, arguments };
            }
            entry
        }

        fn rewrite_expr(
            &mut self,
            expr: &Expr,
            typed_pids: &HashMap<String, Type>,
        ) -> Result<Expr> {
            if let Some(mapped) = celc_parser::comprehension::map_children(expr, &mut |child| {
                self.rewrite_expr(child, typed_pids)
            }) {
                return mapped;
            }
            Ok(match expr {
                Expr::Typed { ty, expression } => {
                    let (mapped_ty, _) = rewrite_proc_type(ty)?;
                    Expr::Typed {
                        ty: mapped_ty,
                        expression: Box::new(self.rewrite_expr(expression, typed_pids)?),
                    }
                }
                Expr::Try(t) => Expr::Try(Box::new(celc_parser::TryCatchExpr {
                    body: self.rewrite_stmts(&t.body, typed_pids)?,
                    of_matcher: match &t.of_matcher {
                        Some((s, e)) => Some((s.clone(), Box::new(self.rewrite_expr(e, typed_pids)?))),
                        None => None,
                    },
                    catch_matcher: match &t.catch_matcher {
                        Some((s, ht, e)) => Some((s.clone(), *ht, Box::new(self.rewrite_expr(e, typed_pids)?))),
                        None => None,
                    },
                    after_body: self.rewrite_stmts(&t.after_body, typed_pids)?,
                })),
                Expr::Case { scrutinee, arms } => Expr::Case {
                    scrutinee: Box::new(self.rewrite_expr(scrutinee, typed_pids)?),
                    arms: arms
                        .iter()
                        .map(|arm| {
                            let saved = self.active_reply_ty.clone();
                            if let Pattern::Variant { name, .. } = &arm.pattern {
                                if let Some((owner, var)) = name.rsplit_once("::") {
                                    if let Some(rty) = self
                                        .pre_reply_by_variant
                                        .get(&(owner.to_owned(), var.to_owned()))
                                    {
                                        self.active_reply_ty = Some((plain(owner), rty.clone()));
                                    }
                                }
                            }
                            let body = self.rewrite_stmts(&arm.body, typed_pids);
                            self.active_reply_ty = saved;
                            let pat = match &arm.pattern {
                                Pattern::Variant { name, binding } => Pattern::Variant { name: rewrite_proc_ctor_name(name), binding: binding.clone() },
                                other => other.clone(),
                            };
                            Ok(MatchArm {
                                pattern: pat,
                                body: body?,
                            })
                        })
                        .collect::<Result<Vec<_>>>()?,
                },
                Expr::Call { callee, arguments } => {
                    let args: Vec<Expr> = arguments
                        .iter()
                        .map(|a| self.rewrite_expr(a, typed_pids))
                        .collect::<Result<Vec<_>>>()?;
                    if let Some(name) = celc_parser::runtime_primitives::direct_callee(callee) {
                        if (name == "tcp::controlling_process"
                            || name.ends_with("_std_3_tcp__controlling_process")
                            || name == "udp::controlling_process"
                            || name.ends_with("_std_3_udp__controlling_process")
                            || name == ps::PROC_TCP_CONTROLLING_PROCESS)
                            && args.len() == 2
                        {
                            return Ok(mk_call(ps::PROC_TCP_CONTROLLING_PROCESS, args));
                        }
                        if (name == "tcp::linger_close"
                            || name.ends_with("_std_3_tcp__linger_close")
                            || name == ps::PROC_TCP_LINGER_CLOSE)
                            && args.len() == 1
                        {
                            return Ok(mk_call(ps::PROC_TCP_LINGER_CLOSE, args));
                        }
                        if (name == "tls::listen_alpn"
                            || name.ends_with("_std_3_tls__listen_alpn")
                            || name == ps::PROC_TLS_LISTEN)
                            && args.len() == 4
                        {
                            return Ok(mk_call(ps::PROC_TLS_LISTEN, args));
                        }
                        if (name == "tls::connect_opts"
                            || name.ends_with("_std_3_tls__connect_opts"))
                            && args.len() == 5
                        {
                            let mut a = args;
                            a.push(Expr::UnsignedInteger(u64::MAX));
                            return Ok(mk_call(ps::PROC_TLS_CONNECT, a));
                        }
                        if (name == "tls::connect_opts_timeout"
                            || name.ends_with("_std_3_tls__connect_opts_timeout")
                            || name == ps::PROC_TLS_CONNECT)
                            && args.len() == 6
                        {
                            return Ok(mk_call(ps::PROC_TLS_CONNECT, args));
                        }
                        if (name == "tls::upgrade_client"
                            || name.ends_with("_std_3_tls__upgrade_client"))
                            && args.len() == 5
                        {
                            let mut a = args;
                            a.push(Expr::UnsignedInteger(u64::MAX));
                            return Ok(mk_call(ps::PROC_TLS_UPGRADE_CLIENT, a));
                        }
                        if (name == "tls::upgrade_client_timeout"
                            || name.ends_with("_std_3_tls__upgrade_client_timeout")
                            || name == ps::PROC_TLS_UPGRADE_CLIENT)
                            && args.len() == 6
                        {
                            return Ok(mk_call(ps::PROC_TLS_UPGRADE_CLIENT, args));
                        }
                        if (name == "tls::handshake"
                            || name.ends_with("_std_3_tls__handshake"))
                            && args.len() == 1
                        {
                            let mut a = args;
                            a.push(Expr::UnsignedInteger(u64::MAX));
                            return Ok(mk_call(ps::PROC_TLS_HANDSHAKE, a));
                        }
                        if (name == "tls::handshake_timeout"
                            || name.ends_with("_std_3_tls__handshake_timeout")
                            || name == ps::PROC_TLS_HANDSHAKE)
                            && args.len() == 2
                        {
                            return Ok(mk_call(ps::PROC_TLS_HANDSHAKE, args));
                        }
                        if (name == "tls::alpn_protocol"
                            || name.ends_with("_std_3_tls__alpn_protocol")
                            || name == ps::PROC_TLS_ALPN_PROTOCOL)
                            && args.len() == 1
                        {
                            return Ok(mk_call(ps::PROC_TLS_ALPN_PROTOCOL, args));
                        }
                        if (name == "http3::peer_addr"
                            || name.ends_with("_std_5_http3__peer_addr")
                            || name == ps::PROC_H3_PEER_ADDR)
                            && args.len() == 1
                        {
                            return Ok(mk_call(ps::PROC_H3_PEER_ADDR, args));
                        }
                        if (name == "http3::controlling_process"
                            || name.ends_with("_std_5_http3__controlling_process")
                            || name == ps::PROC_H3_CONTROLLING_PROCESS)
                            && args.len() == 2
                        {
                            return Ok(mk_call(ps::PROC_H3_CONTROLLING_PROCESS, args));
                        }
                        if (name == "http3::connect_opts"
                            || name.ends_with("_std_5_http3__connect_opts"))
                            && args.len() == 4
                        {
                            let mut a = args;
                            a.push(Expr::UnsignedInteger(u64::MAX));
                            return Ok(mk_call(ps::PROC_H3_CONNECT, a));
                        }
                        if (name == "http3::connect_opts_timeout"
                            || name.ends_with("_std_5_http3__connect_opts_timeout")
                            || name == ps::PROC_H3_CONNECT)
                            && args.len() == 5
                        {
                            return Ok(mk_call(ps::PROC_H3_CONNECT, args));
                        }
                        // Auto-type `gen_server:bind_from(req, from)` from active `Call::Variant -> ReplyTy`
                        if (name == "bind_from" || name.ends_with("_10_gen_server__bind_from"))
                            && args.len() == 2
                        {
                            if let (Some(from_struct), Some((_req_enum_ty, rty))) =
                                (self.from_struct_name, self.active_reply_ty.clone())
                            {
                                let mut it = args.into_iter();
                                let _req_val = it.next().unwrap();
                                let from_val = it.next().unwrap();
                                let tmp_from = "__cel_proc_bf_from";
                                let rec = Expr::Typed {
                                    ty: Type {
                                        name: from_struct.into(),
                                        arguments: vec![rty],
                                    },
                                    expression: Box::new(Expr::Record {
                                        name: from_struct.into(),
                                        fields: vec![
                                            (
                                                "caller".into(),
                                                Expr::Field {
                                                    base: Box::new(Expr::Variable(tmp_from.into())),
                                                    name: "caller".into(),
                                                },
                                            ),
                                            (
                                                "reply_token".into(),
                                                Expr::Field {
                                                    base: Box::new(Expr::Variable(tmp_from.into())),
                                                    name: "reply_token".into(),
                                                },
                                            ),
                                        ],
                                    }),
                                };
                                return Ok(Expr::Case {
                                    scrutinee: Box::new(Expr::Boolean(true)),
                                    arms: vec![MatchArm {
                                        pattern: Pattern::Wildcard,
                                        body: vec![
                                            Statement::Let {
                                                name: tmp_from.into(),
                                                ty: None,
                                                value: from_val,
                                            },
                                            Statement::Expr(rec),
                                        ],
                                    }],
                                });
                            }
                        }
                        // Enforce static `Pid<M>` message type when sending via `!` or `process:send`
                        if (name == ps::PROC_SEND_OP
                            || name.ends_with("_std_7_process__send"))
                            && args.len() == 2
                        {
                            if let Expr::Variable(target_var) = bare(&args[0]) {
                                if let Some(expected_msg_ty) = typed_pids.get(target_var) {
                                    let checked_msg = Expr::Typed {
                                        ty: expected_msg_ty.clone(),
                                        expression: Box::new(args[1].clone()),
                                    };
                                    return Ok(Expr::Call {
                                        callee: Box::new(self.rewrite_expr(callee, typed_pids)?),
                                        arguments: vec![args[0].clone(), checked_msg],
                                    });
                                }
                            }
                        }

                        // Normalize `Fn<void>` spawn arguments on stdlib or intrinsic spawn calls
                        if (matches!(
                            name,
                            ps::PROC_SPAWN_FN
                                | ps::PROC_SPAWN_LINK_FN
                                | ps::PROC_SPAWN_MONITOR_FN
                        ) || name.ends_with("_std_7_process__spawn")
                            || name.ends_with("_std_7_process__spawn_link")
                            || name.ends_with("_std_7_process__spawn_monitor"))
                            && args.len() == 1
                        {
                            let entry = self.normalize_spawn_entry(args.into_iter().next().unwrap());
                            return Ok(Expr::Call {
                                callee: Box::new(self.rewrite_expr(callee, typed_pids)?),
                                arguments: vec![entry],
                            });
                        }

                        // Unqualified C1M Erlang process operations:
                        if name == "self" && args.is_empty() {
                            return Ok(mk_call(ps::PROC_SELF, Vec::new()));
                        }
                        if name == "make_ref" && args.is_empty() && self.actors.is_empty() {
                            return Ok(mk_call(ps::PROC_MAKE_REF, Vec::new()));
                        }
                        if name == "spawn"
                            && args.len() == 1
                            && !is_legacy_actor_arg_owned(&args[0], self.actors)
                        {
                            let entry = self.normalize_spawn_entry(args.into_iter().next().unwrap());
                            return Ok(mk_call(ps::PROC_SPAWN_FN, vec![entry]));
                        }
                        if name == "spawn_link" && args.len() == 1 {
                            let entry = self.normalize_spawn_entry(args.into_iter().next().unwrap());
                            return Ok(mk_call(ps::PROC_SPAWN_LINK_FN, vec![entry]));
                        }
                        if name == "spawn_monitor" && args.len() == 1 {
                            let entry = self.normalize_spawn_entry(args.into_iter().next().unwrap());
                            return Ok(mk_call(ps::PROC_SPAWN_MONITOR_FN, vec![entry]));
                        }
                        if name == "link" && args.len() == 1 {
                            return Ok(mk_call(ps::PROC_LINK, args));
                        }
                        if name == "unlink" && args.len() == 1 {
                            return Ok(mk_call(ps::PROC_UNLINK, args));
                        }
                        if name == "trap_exit" && args.len() == 1 {
                            return Ok(mk_call(ps::PROC_TRAP_EXIT, args));
                        }
                        if name == "monitor" && args.len() == 1 {
                            return Ok(mk_call(ps::PROC_MONITOR, args));
                        }
                        if name == "demonitor" && args.len() == 1 {
                            return Ok(mk_call(
                                ps::PROC_DEMONITOR,
                                vec![args.into_iter().next().unwrap(), Expr::Boolean(false)],
                            ));
                        }
                        if name == "demonitor"
                            && args.len() == 2
                            && !is_legacy_actor_arg_owned(&args[1], self.actors)
                        {
                            return Ok(mk_call(ps::PROC_DEMONITOR, args));
                        }
                        if name == "register" && args.len() == 2 {
                            return Ok(mk_call(ps::PROC_REGISTER, args));
                        }
                        if name == "unregister" && args.len() == 1 {
                            return Ok(mk_call(ps::PROC_UNREGISTER, args));
                        }
                        if name == "whereis" && args.len() == 1 {
                            return Ok(mk_call(ps::PROC_WHEREIS, args));
                        }
                        if name == "exit" && args.len() == 1 {
                            let r = coerce_atom_or_reason_expr(args.into_iter().next().unwrap());
                            return Ok(mk_call(ps::PROC_EXIT_SELF, vec![r]));
                        }
                        if name == "exit" && args.len() == 2 {
                            let mut it = args.into_iter();
                            let target = it.next().unwrap();
                            let r = coerce_atom_or_reason_expr(it.next().unwrap());
                            return Ok(mk_call(ps::PROC_EXIT_SIGNAL, vec![target, r]));
                        }
                    }
                    Expr::Call {
                        callee: Box::new(self.rewrite_expr(callee, typed_pids)?),
                        arguments: args,
                    }
                }
                Expr::Unary { operator, operand } => Expr::Unary {
                    operator: operator.clone(),
                    operand: Box::new(self.rewrite_expr(operand, typed_pids)?),
                },
                Expr::Binary {
                    operator,
                    left,
                    right,
                } => Expr::Binary {
                    operator: operator.clone(),
                    left: Box::new(self.rewrite_expr(left, typed_pids)?),
                    right: Box::new(self.rewrite_expr(right, typed_pids)?),
                },
                Expr::Group(inner) => {
                    Expr::Group(Box::new(self.rewrite_expr(inner, typed_pids)?))
                }
                Expr::Field { base, name } => Expr::Field {
                    base: Box::new(self.rewrite_expr(base, typed_pids)?),
                    name: name.clone(),
                },
                Expr::Variable(v)
                    if v.starts_with("ExitReason::") || v.starts_with("Timeout::") =>
                {
                    Expr::Variable(rewrite_proc_ctor_name(v))
                }
                Expr::Record { name, fields } => Expr::Record {
                    name: if name == "ProcessInfo" {
                        PROC_INFO_TYPE.into()
                    } else {
                        name.clone()
                    },
                    fields: fields
                        .iter()
                        .map(|(k, v)| Ok((k.clone(), self.rewrite_expr(v, typed_pids)?)))
                        .collect::<Result<Vec<_>>>()?,
                },
                Expr::Array(items) => Expr::Array(
                    items
                        .iter()
                        .map(|e| self.rewrite_expr(e, typed_pids))
                        .collect::<Result<Vec<_>>>()?,
                ),
                Expr::Index { base, index } => Expr::Index {
                    base: Box::new(self.rewrite_expr(base, typed_pids)?),
                    index: Box::new(self.rewrite_expr(index, typed_pids)?),
                },
                Expr::Slice { base, start, end } => Expr::Slice {
                    base: Box::new(self.rewrite_expr(base, typed_pids)?),
                    start: start
                        .as_ref()
                        .map(|s| self.rewrite_expr(s, typed_pids).map(Box::new))
                        .transpose()?,
                    end: end
                        .as_ref()
                        .map(|e| self.rewrite_expr(e, typed_pids).map(Box::new))
                        .transpose()?,
                },
                other => other.clone(),
            })
        }

        fn rewrite_stmts(
            &mut self,
            stmts: &[Statement],
            parent_pids: &HashMap<String, Type>,
        ) -> Result<Vec<Statement>> {
            let mut local_pids = parent_pids.clone();
            let mut out = Vec::with_capacity(stmts.len());
            for stmt in stmts {
                out.push(match stmt {
                    Statement::Let { name, ty, value } => {
                        let mapped_value = self.rewrite_expr(value, &local_pids)?;
                        let mapped_ty = match ty {
                            Some(t) => {
                                let (mt, pid_msg) = rewrite_proc_type(t)?;
                                if let Some(m) = pid_msg {
                                    local_pids.insert(name.clone(), m);
                                } else {
                                    local_pids.remove(name);
                                }
                                Some(mt)
                            }
                            None => {
                                local_pids.remove(name);
                                None
                            }
                        };
                        Statement::Let {
                            name: name.clone(),
                            ty: mapped_ty,
                            value: mapped_value,
                        }
                    }
                    Statement::Expr(e) => Statement::Expr(self.rewrite_expr(e, &local_pids)?),
                    Statement::Return(e) => Statement::Return(
                        e.as_ref()
                            .map(|v| self.rewrite_expr(v, &local_pids))
                            .transpose()?,
                    ),
                    Statement::Block(b) => {
                        Statement::Block(self.rewrite_stmts(b, &local_pids)?)
                    }
                    Statement::If {
                        condition,
                        then_body,
                        else_body,
                    } => Statement::If {
                        condition: self.rewrite_expr(condition, &local_pids)?,
                        then_body: self.rewrite_stmts(then_body, &local_pids)?,
                        else_body: self.rewrite_stmts(else_body, &local_pids)?,
                    },
                    Statement::While { condition, body } => Statement::While {
                        condition: self.rewrite_expr(condition, &local_pids)?,
                        body: self.rewrite_stmts(body, &local_pids)?,
                    },
                    Statement::For {
                        name,
                        iterable,
                        body,
                    } => {
                        let mut inner = local_pids.clone();
                        inner.remove(name);
                        Statement::For {
                            name: name.clone(),
                            iterable: self.rewrite_expr(iterable, &local_pids)?,
                            body: self.rewrite_stmts(body, &inner)?,
                        }
                    }
                    Statement::Match { scrutinee, arms } => Statement::Match {
                        scrutinee: self.rewrite_expr(scrutinee, &local_pids)?,
                        arms: arms
                            .iter()
                            .map(|arm| {
                                let mut inner = local_pids.clone();
                                if let Pattern::Variant {
                                    name,
                                    binding,
                                } = &arm.pattern
                                {
                                    if let Some(b) = binding {
                                        inner.remove(b);
                                    }
                                    let saved = self.active_reply_ty.clone();
                                    if let Some((owner, var)) = name.rsplit_once("::") {
                                        if let Some(rty) = self
                                            .pre_reply_by_variant
                                            .get(&(owner.to_owned(), var.to_owned()))
                                        {
                                            self.active_reply_ty = Some((plain(owner), rty.clone()));
                                        }
                                    }
                                    let body = self.rewrite_stmts(&arm.body, &inner);
                                    self.active_reply_ty = saved;
                                    return Ok(MatchArm {
                                        pattern: Pattern::Variant { name: rewrite_proc_ctor_name(name), binding: binding.clone() },
                                        body: body?,
                                    });
                                }
                                Ok(MatchArm {
                                    pattern: arm.pattern.clone(),
                                    body: self.rewrite_stmts(&arm.body, &inner)?,
                                })
                            })
                            .collect::<Result<Vec<_>>>()?,
                    },
                    Statement::Break | Statement::Continue => stmt.clone(),
                });
            }
            Ok(out)
        }

        fn rewrite_fn(&mut self, f: &mut Function) -> Result<()> {
            let mut pids = HashMap::new();
            for p in &mut f.params {
                let (mt, pid_msg) = rewrite_proc_type(&p.ty)?;
                p.ty = mt;
                if let Some(m) = pid_msg {
                    pids.insert(p.name.clone(), m);
                }
            }
            if let Some(out) = &mut f.output {
                *out = rewrite_proc_type(out)?.0;
            }
            f.body = self.rewrite_stmts(&f.body, &pids)?;
            Ok(())
        }
    }

    {
        let mut ctx = PreCtx {
            actors: &actors,
            fn_outputs: &fn_outputs,
            pre_reply_by_variant: &pre_reply_by_variant,
            from_struct_name: from_struct_name.as_deref(),
            active_reply_ty: None,
            lambdas_to_voidify: &mut lambdas_to_voidify,
            void_wrappers: &mut void_wrappers,
            wrap_counter: &mut wrap_counter,
        };
        for imp in &mut program.impls {
            imp.for_type = rewrite_proc_type(&imp.for_type)?.0;
            for assoc in &mut imp.associated_types {
                assoc.ty = rewrite_proc_type(&assoc.ty)?.0;
            }
            for m in &mut imp.methods {
                ctx.rewrite_fn(m)?;
            }
        }
        for item in &mut program.items {
            match item {
                Item::Function(f) => ctx.rewrite_fn(f)?,
                Item::Actor(a) => {
                    for p in &mut a.params {
                        p.ty = rewrite_proc_type(&p.ty)?.0;
                    }
                    for s in &mut a.state {
                        s.ty = rewrite_proc_type(&s.ty)?.0;
                        s.initial = ctx.rewrite_expr(&s.initial, &HashMap::new())?;
                    }
                    for h in &mut a.handlers {
                        ctx.rewrite_fn(h)?;
                    }
                }
            }
        }
    }

    if !lambdas_to_voidify.is_empty() {
        for item in &mut program.items {
            if let Item::Function(f) = item {
                if lambdas_to_voidify.contains(&f.name) {
                    if let Some(out_ty) = &f.output {
                        if celc_parser::is_inferred_lambda_type(&out_ty.name) {
                            let out_param = out_ty.name.clone();
                            if let Some(pos) = f.type_params.iter().position(|p| *p == out_param) {
                                f.type_params.remove(pos);
                                if pos < f.type_bounds.len() {
                                    f.type_bounds.remove(pos);
                                }
                            }
                        }
                    }
                    f.output = None;
                    voidify_body(&mut f.body);
                }
            }
        }
    }
    for w in void_wrappers {
        program.items.push(Item::Function(w));
    }

    // 3. Inject `Fn<void>` callable entry + `PROC_SPAWN_*` / `PROC_GS_START*` signatures
    //    BEFORE `callables::prepare` runs so `Fn<void>` defunctionalizes cleanly.
    let fn_void_ty = Type {
        name: "Fn".into(),
        arguments: vec![plain(VOID_TYPE)],
    };
    let declared_fns: HashSet<String> = program
        .items
        .iter()
        .filter_map(|i| match i {
            Item::Function(f) => Some(f.name.clone()),
            _ => None,
        })
        .collect();

    if !declared_fns.contains(RUN_SPAWNED_ENTRY) {
        program.items.push(Item::Function(Function {
            name: RUN_SPAWNED_ENTRY.into(),
            type_params: Vec::new(),
            type_bounds: Vec::new(),
            where_clause: Vec::new(),
            is_async: true,
            public: false,
            message_id: None,
            params: vec![Parameter {
                name: "entry".into(),
                ty: fn_void_ty.clone(),
            }],
            output: None,
            body: vec![Statement::Expr(Expr::Call {
                callee: Box::new(Expr::Variable("entry".into())),
                arguments: Vec::new(),
            })],
        }));
    }

    let pid_ty = plain(ps::PROC_PID_TYPE);
    let mref_ty = plain(ps::PROC_MONITOR_REF_TYPE);
    let pid_mref_tuple = Type {
        name: TUPLE_TYPE.into(),
        arguments: vec![pid_ty.clone(), mref_ty],
    };

    for (name, params, output) in [
        (
            ps::PROC_SPAWN_FN,
            vec![Parameter {
                name: "entry".into(),
                ty: fn_void_ty.clone(),
            }],
            Some(pid_ty.clone()),
        ),
        (
            ps::PROC_SPAWN_LINK_FN,
            vec![Parameter {
                name: "entry".into(),
                ty: fn_void_ty.clone(),
            }],
            Some(pid_ty.clone()),
        ),
        (
            ps::PROC_SPAWN_MONITOR_FN,
            vec![Parameter {
                name: "entry".into(),
                ty: fn_void_ty.clone(),
            }],
            Some(pid_mref_tuple.clone()),
        ),
        (
            ps::PROC_GS_START,
            vec![
                Parameter {
                    name: "mode".into(),
                    ty: plain("u64"),
                },
                Parameter {
                    name: "entry".into(),
                    ty: fn_void_ty.clone(),
                },
            ],
            Some(Type {
                name: "Result".into(),
                arguments: vec![pid_ty, plain(PROC_EXIT_REASON_TYPE)],
            }),
        ),
        (
            ps::PROC_GS_START_MONITOR,
            vec![Parameter {
                name: "entry".into(),
                ty: fn_void_ty,
            }],
            Some(Type {
                name: "Result".into(),
                arguments: vec![pid_mref_tuple, plain(PROC_EXIT_REASON_TYPE)],
            }),
        ),
        (
            ps::PROC_TCP_CONTROLLING_PROCESS,
            vec![
                Parameter {
                    name: "socket".into(),
                    ty: plain("u64"),
                },
                Parameter {
                    name: "new_owner".into(),
                    ty: plain(ps::PROC_PID_TYPE),
                },
            ],
            Some(Type {
                name: "Result".into(),
                arguments: vec![plain("bool"), plain("String")],
            }),
        ),
        (
            ps::PROC_TCP_LINGER_CLOSE,
            vec![Parameter {
                name: "socket".into(),
                ty: plain("u64"),
            }],
            Some(Type {
                name: "Result".into(),
                arguments: vec![plain("bool"), plain("String")],
            }),
        ),
        (
            ps::PROC_TLS_LISTEN,
            vec![
                Parameter { name: "addr".into(), ty: plain("String") },
                Parameter { name: "cert".into(), ty: plain("String") },
                Parameter { name: "key".into(), ty: plain("String") },
                Parameter { name: "alpn".into(), ty: plain("String") },
            ],
            Some(Type {
                name: "Result".into(),
                arguments: vec![plain("u64"), plain("String")],
            }),
        ),
        (
            ps::PROC_TLS_CONNECT,
            vec![
                Parameter { name: "addr".into(), ty: plain("String") },
                Parameter { name: "server_name".into(), ty: plain("String") },
                Parameter { name: "ca".into(), ty: plain("String") },
                Parameter { name: "verify_none".into(), ty: plain("bool") },
                Parameter { name: "alpn".into(), ty: plain("String") },
                Parameter { name: "timeout_ms".into(), ty: plain("u64") },
            ],
            Some(Type {
                name: "Result".into(),
                arguments: vec![plain("u64"), plain("String")],
            }),
        ),
        (
            ps::PROC_TLS_UPGRADE_CLIENT,
            vec![
                Parameter { name: "socket".into(), ty: plain("u64") },
                Parameter { name: "server_name".into(), ty: plain("String") },
                Parameter { name: "ca".into(), ty: plain("String") },
                Parameter { name: "verify_none".into(), ty: plain("bool") },
                Parameter { name: "alpn".into(), ty: plain("String") },
                Parameter { name: "timeout_ms".into(), ty: plain("u64") },
            ],
            Some(Type {
                name: "Result".into(),
                arguments: vec![plain("Binary"), plain("String")],
            }),
        ),
        (
            ps::PROC_TLS_HANDSHAKE,
            vec![
                Parameter { name: "socket".into(), ty: plain("u64") },
                Parameter { name: "timeout_ms".into(), ty: plain("u64") },
            ],
            Some(Type {
                name: "Result".into(),
                arguments: vec![plain("Binary"), plain("String")],
            }),
        ),
        (
            ps::PROC_TLS_ALPN_PROTOCOL,
            vec![Parameter {
                name: "socket".into(),
                ty: plain("u64"),
            }],
            Some(Type {
                name: "Result".into(),
                arguments: vec![plain("String"), plain("String")],
            }),
        ),
        (
            ps::PROC_H3_PEER_ADDR,
            vec![Parameter {
                name: "handle".into(),
                ty: plain("u64"),
            }],
            Some(Type {
                name: "Result".into(),
                arguments: vec![plain("String"), plain("String")],
            }),
        ),
        (
            ps::PROC_H3_CONTROLLING_PROCESS,
            vec![
                Parameter { name: "handle".into(), ty: plain("u64") },
                Parameter { name: "new_owner".into(), ty: plain(ps::PROC_PID_TYPE) },
            ],
            Some(Type {
                name: "Result".into(),
                arguments: vec![plain("bool"), plain("String")],
            }),
        ),
        (
            ps::PROC_H3_CONNECT,
            vec![
                Parameter { name: "addr".into(), ty: plain("String") },
                Parameter { name: "server_name".into(), ty: plain("String") },
                Parameter { name: "ca".into(), ty: plain("String") },
                Parameter { name: "verify_none".into(), ty: plain("bool") },
                Parameter { name: "timeout_ms".into(), ty: plain("u64") },
            ],
            Some(Type {
                name: "Result".into(),
                arguments: vec![plain("u64"), plain("String")],
            }),
        ),
    ] {
        if !declared_fns.contains(name) {
            program
                .items
                .push(Item::Function(async_sig(name.into(), params, output)));
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Phase 2: Post-Monomorphization Concrete Specialization
// ---------------------------------------------------------------------------

struct TypeTables {
    structs: HashMap<String, Vec<(String, Type)>>,
    enums: HashMap<String, Vec<(String, Option<Type>)>>,
    fn_sigs: HashMap<String, (Vec<Type>, Option<Type>)>,
    reply_by_variant: HashMap<(String, String), Type>,
    replies_by_enum: HashMap<String, Vec<(String, Type)>>,
    stage_reply_helpers: HashMap<String, Type>,
    generic_stage_reply_arg_idx: HashMap<String, usize>,
    call_error_ty: Type,
    has_local_ref_struct: bool,
    retain_meta: bool,
}

impl TypeTables {
    fn from_program(program: &mut Program, retain_meta: bool) -> Self {
        let mut structs = HashMap::new();
        let mut enums = HashMap::new();
        let mut call_error_ty = plain("__cel_proc_CallError");
        for td in &program.types {
            match td {
                TypeDecl::Struct(s) => {
                    structs.insert(
                        s.name.clone(),
                        s.fields
                            .iter()
                            .map(|f| (f.name.clone(), f.ty.clone()))
                            .collect(),
                    );
                }
                TypeDecl::Enum(e) => {
                    if e.name == "CallError" || e.name.ends_with("_9_CallError") {
                        call_error_ty = plain(&e.name);
                    }
                    enums.insert(
                        e.name.clone(),
                        e.variants
                            .iter()
                            .map(|v| (v.name.clone(), v.payload.clone()))
                            .collect(),
                    );
                }
            }
        }

        let mut reply_by_variant = HashMap::new();
        let mut replies_by_enum: HashMap<String, Vec<(String, Type)>> = HashMap::new();
        program.items.retain(|item| match item {
            Item::Function(f) if ps::is_gs_reply_meta(&f.name) => {
                if f.params.len() >= 2 {
                    let enum_name = f.params[0].ty.name.clone();
                    let variant_name = f.params[1].name.clone();
                    let reply_ty = f
                        .output
                        .clone()
                        .unwrap_or_else(|| f.params[1].ty.clone());
                    reply_by_variant.insert((enum_name.clone(), variant_name.clone()), reply_ty.clone());
                    replies_by_enum
                        .entry(enum_name)
                        .or_default()
                        .push((variant_name, reply_ty));
                }
                !retain_meta
            }
            _ => true,
        });

        let mut fn_sigs = HashMap::new();
        let mut stage_reply_helpers = HashMap::new();
        let mut generic_stage_reply_arg_idx = HashMap::new();
        for item in &program.items {
            if let Item::Function(f) = item {
                if !f.type_params.is_empty() {
                    if fn_calls_stage_reply(&f.body) {
                        if let Some(resp_var) = find_stage_reply_arg_var(&f.body) {
                            if let Some(pos) = f.params.iter().position(|p| p.name == resp_var) {
                                generic_stage_reply_arg_idx.insert(f.name.clone(), pos);
                            }
                        }
                    }
                    continue;
                }
                let param_tys: Vec<Type> = f.params.iter().map(|p| p.ty.clone()).collect();
                fn_sigs.insert(f.name.clone(), (param_tys, f.output.clone()));
                if fn_calls_stage_reply(&f.body) {
                    // `reply(resp, ...)` passes `resp` at index 0; `stop_reply(reason, resp, ...)` passes `resp` at index 1.
                    if let Some(resp_var) = find_stage_reply_arg_var(&f.body) {
                        if let Some(p) = f.params.iter().find(|p| p.name == resp_var) {
                            stage_reply_helpers.insert(f.name.clone(), p.ty.clone());
                        }
                    }
                }
            }
        }

        if !enums.contains_key(&call_error_ty.name) {
            program.types.push(TypeDecl::Enum(EnumDecl {
                name: "__cel_proc_CallError".into(),
                type_params: Vec::new(),
                type_bounds: Vec::new(),
                where_clause: Vec::new(),
                public: true,
                variants: vec![
                    EnumVariant {
                        name: "Timeout".into(),
                        payload: None,
                    },
                    EnumVariant {
                        name: "Exit".into(),
                        payload: Some(plain("String")),
                    },
                    EnumVariant {
                        name: "Cancelled".into(),
                        payload: None,
                    },
                ],
            }));
            call_error_ty = plain("__cel_proc_CallError");
        }

        let has_local_ref_struct = structs.contains_key(REF_TYPE);
        Self {
            structs,
            enums,
            fn_sigs,
            reply_by_variant,
            replies_by_enum,
            stage_reply_helpers,
            generic_stage_reply_arg_idx,
            call_error_ty,
            has_local_ref_struct,
            retain_meta,
        }
    }

    fn struct_field_ty(&self, base_ty: &Type, field: &str) -> Option<Type> {
        if base_ty.name == TUPLE_TYPE {
            let arity = base_ty.arguments.len();
            for i in 0..arity {
                if tuple_field(arity, i) == field {
                    return base_ty.arguments.get(i).cloned();
                }
            }
            return None;
        }
        self.structs
            .get(&base_ty.name)?
            .iter()
            .find(|(n, _)| n == field)
            .map(|(_, t)| t.clone())
    }

    fn variant_payload_ty(&self, scrutinee_ty: Option<&Type>, variant_name: &str) -> Option<Type> {
        if let Some((owner, vname)) = variant_name.rsplit_once("::") {
            return self
                .enums
                .get(owner)?
                .iter()
                .find(|(n, _)| n == vname)
                .and_then(|(_, p)| p.clone());
        }
        match variant_name {
            "Some" => scrutinee_ty
                .filter(|t| t.name == "Option")
                .and_then(|t| t.arguments.first().cloned()),
            "Ok" => scrutinee_ty
                .filter(|t| t.name == "Result")
                .and_then(|t| t.arguments.first().cloned()),
            "Err" => scrutinee_ty
                .filter(|t| t.name == "Result")
                .and_then(|t| t.arguments.get(1).cloned()),
            _ => None,
        }
    }

    fn infer_expr_type(
        &self,
        expr: &Expr,
        locals: &HashMap<String, Type>,
        expected: Option<&Type>,
    ) -> Option<Type> {
        match expr {
            Expr::Group(inner) => self.infer_expr_type(inner, locals, expected),
            Expr::Typed { ty, .. } => Some(ty.clone()),
            Expr::Boolean(_) => Some(plain("bool")),
            Expr::Atom(_) => Some(plain("atom")),
            Expr::String(_) => Some(plain("String")),
            Expr::Char(_) => Some(plain("char")),
            Expr::Float(_) => Some(plain("f64")),
            Expr::UnsignedInteger(_) => Some(plain("u64")),
            Expr::Integer(n) => {
                if *n >= 0 {
                    if let Some(exp) = expected {
                        if matches!(
                            exp.name.as_str(),
                            "u8" | "u16" | "u32" | "u64" | "u128" | "i8" | "i16" | "i32" | "i64" | "i128"
                        ) {
                            return Some(exp.clone());
                        }
                    }
                }
                Some(plain("i64"))
            }
            Expr::BinaryLiteral(_) => Some(plain("Binary")),
            Expr::Variable(name) => {
                if name == "None" {
                    return expected.filter(|t| t.name == "Option").cloned();
                }
                if let Some((owner, _)) = name.rsplit_once("::") {
                    if self.enums.contains_key(owner) {
                        return Some(plain(owner));
                    }
                }
                locals.get(name).cloned()
            }
            Expr::Field { base, name } => {
                let bty = self.infer_expr_type(base, locals, None)?;
                self.struct_field_ty(&bty, name)
            }
            Expr::Record { name, fields } => {
                if name == TUPLE_TYPE {
                    let arity = fields.len();
                    let mut elems = Vec::with_capacity(arity);
                    for idx in 0..arity {
                        let fname = tuple_field(arity, idx);
                        let fexpr = fields.iter().find(|(n, _)| *n == fname).map(|(_, e)| e)?;
                        let exp_elem = expected
                            .filter(|t| t.name == TUPLE_TYPE && t.arguments.len() == arity)
                            .and_then(|t| t.arguments.get(idx));
                        elems.push(self.infer_expr_type(fexpr, locals, exp_elem)?);
                    }
                    return Some(Type {
                        name: TUPLE_TYPE.into(),
                        arguments: elems,
                    });
                }
                Some(plain(name))
            }
            Expr::Array(items) => {
                let exp_elem = expected
                    .filter(|t| matches!(t.name.as_str(), "Vec" | "Array"))
                    .and_then(|t| t.arguments.first());
                let elem_ty = if let Some(first) = items.first() {
                    self.infer_expr_type(first, locals, exp_elem)?
                } else {
                    exp_elem?.clone()
                };
                Some(Type {
                    name: "Vec".into(),
                    arguments: vec![elem_ty],
                })
            }
            Expr::Index { base, .. } => {
                let bty = self.infer_expr_type(base, locals, None)?;
                bty.arguments.first().cloned()
            }
            Expr::Unary { operator, operand } => match operator.as_str() {
                "await" => self.infer_expr_type(operand, locals, expected),
                "!" | "not" => Some(plain("bool")),
                "-" | "~" => self.infer_expr_type(operand, locals, expected),
                "try" => {
                    let inner = self.infer_expr_type(operand, locals, None)?;
                    inner.arguments.first().cloned()
                }
                _ => None,
            },
            Expr::Binary {
                operator,
                left,
                right,
            } => match operator.as_str() {
                "==" | "!=" | "<" | "<=" | ">" | ">=" | "&&" | "||" | "andalso" | "orelse" => {
                    Some(plain("bool"))
                }
                "=" => Some(plain(VOID_TYPE)),
                _ => self
                    .infer_expr_type(left, locals, expected)
                    .or_else(|| self.infer_expr_type(right, locals, expected)),
            },
            Expr::Call { callee, arguments } => {
                let Expr::Variable(name) = bare(callee) else {
                    return None;
                };
                if name == "Some" && arguments.len() == 1 {
                    let exp_inner = expected
                        .filter(|t| t.name == "Option")
                        .and_then(|t| t.arguments.first());
                    let inner = self.infer_expr_type(&arguments[0], locals, exp_inner)?;
                    return Some(Type {
                        name: "Option".into(),
                        arguments: vec![inner],
                    });
                }
                if name == "Ok" && arguments.len() == 1 {
                    if let Some(exp) = expected.filter(|t| t.name == "Result") {
                        return Some(exp.clone());
                    }
                    let ok_ty = self.infer_expr_type(&arguments[0], locals, None)?;
                    return Some(Type {
                        name: "Result".into(),
                        arguments: vec![ok_ty, plain("String")],
                    });
                }
                if name == "Err" && arguments.len() == 1 {
                    if let Some(exp) = expected.filter(|t| t.name == "Result") {
                        return Some(exp.clone());
                    }
                    return None;
                }
                if matches!(
                    name.as_str(),
                    "clone"
                        | list_patterns::MATCH_SHAPE
                        | list_patterns::MATCH_SUBJECT
                        | list_patterns::SEQUENCE_INPUT
                        | "__cel_list_pattern_case_bind"
                        | "__cel_list_pattern_bind"
                ) && !arguments.is_empty()
                {
                    return self.infer_expr_type(&arguments[0], locals, expected);
                }
                if name == list_patterns::MATCH_EQUAL {
                    return Some(plain("bool"));
                }
                if name == "len" || name == "str_len" {
                    return Some(plain("u64"));
                }
                if name == "to_string" || name == "str_concat" || name == "str_slice" {
                    return Some(plain("String"));
                }
                if name == "vec_new" || name == "vec_with_capacity" {
                    return expected.filter(|t| t.name == "Vec").cloned();
                }
                if name == "map_new" {
                    return expected.filter(|t| t.name == "Map").cloned();
                }
                if name == ps::PROC_SELF {
                    return Some(plain(ps::PROC_PID_TYPE));
                }
                if name == ps::PROC_MONITOR {
                    return Some(plain(ps::PROC_MONITOR_REF_TYPE));
                }
                if name == ps::PROC_MAKE_REF
                    || name == "make_ref"
                    || name.ends_with("_std_7_process__make_ref")
                {
                    return Some(plain(if self.has_local_ref_struct { REF_TYPE } else { "Ref" }));
                }
                if name == ps::PROC_WHEREIS {
                    return Some(Type {
                        name: "Option".into(),
                        arguments: vec![plain(ps::PROC_PID_TYPE)],
                    });
                }
                if name == ps::PROC_INFO {
                    return Some(Type {
                        name: "Option".into(),
                        arguments: vec![plain(PROC_INFO_TYPE)],
                    });
                }
                if matches!(
                    name.as_str(),
                    ps::PROC_LINK
                        | ps::PROC_TRAP_EXIT
                        | ps::PROC_EXIT_SIGNAL
                        | ps::PROC_DEMONITOR
                        | ps::PROC_REGISTER
                        | ps::PROC_UNREGISTER
                        | ps::PROC_IS_ALIVE
                        | ps::PROC_CANCEL_TIMER
                        | ps::PROC_GS_REPLY_TO
                        | ps::PROC_GS_IS_PARENT
                ) {
                    return Some(plain("bool"));
                }
                if name == ps::PROC_SEND_AFTER || name == ps::PROC_U64_TO_TREF {
                    return Some(plain(ps::PROC_TIMER_REF_TYPE));
                }
                if name == ps::PROC_TREF_TO_U64 {
                    return Some(plain("u64"));
                }
                if name == ps::PROC_READ_TIMER {
                    return Some(Type {
                        name: "Option".into(),
                        arguments: vec![plain("u64")],
                    });
                }
                if let Some(tcp_ret) = infer_proc_tcp_return_type(name) {
                    return Some(tcp_ret);
                }
                if name == ps::PROC_GS_CALL && arguments.len() >= 2 {
                    if let Ok(reply_ty) = self.resolve_gs_call_reply(&arguments[1], locals) {
                        return Some(Type {
                            name: "Result".into(),
                            arguments: vec![reply_ty, self.call_error_ty.clone()],
                        });
                    }
                }
                if let Some((owner, _)) = name.rsplit_once("::") {
                    if self.enums.contains_key(owner) {
                        return Some(plain(owner));
                    }
                }
                self.fn_sigs.get(name).and_then(|(_, out)| out.clone())
            }
            Expr::Try(t) => {
                if let Some((s, of_e)) = &t.of_matcher {
                    let mut of_loc = locals.clone();
                    if let Some(bt) = self.infer_block_tail(&t.body, locals, None) {
                        of_loc.insert(s.clone(), bt);
                    }
                    if let Some(ty) = self.infer_expr_type(of_e, &of_loc, expected) {
                        if ty.name != VOID_TYPE {
                            return Some(ty);
                        }
                    }
                } else if let Some(ty) = self.infer_block_tail(&t.body, locals, expected) {
                    if ty.name != VOID_TYPE {
                        return Some(ty);
                    }
                }
                if let Some((s, ht, catch_e)) = &t.catch_matcher {
                    let mut c_loc = locals.clone();
                    let mut args = vec![plain("atom"), plain("atom")];
                    if *ht {
                        args.push(plain("String"));
                    }
                    c_loc.insert(s.clone(), Type { name: celc_parser::TUPLE_TYPE.into(), arguments: args });
                    if let Some(ty) = self.infer_expr_type(catch_e, &c_loc, expected) {
                        if ty.name != VOID_TYPE {
                            return Some(ty);
                        }
                    }
                }
                expected.cloned()
            }
            Expr::Case { scrutinee, arms } => {
                let sty = self.infer_expr_type(scrutinee, locals, None);
                for arm in arms {
                    let mut arm_locals = locals.clone();
                    self.bind_pattern_locals(&arm.pattern, sty.as_ref(), &mut arm_locals);
                    if let Some(t) = self.infer_block_tail(&arm.body, &arm_locals, expected) {
                        if t.name != VOID_TYPE {
                            return Some(t);
                        }
                    }
                }
                expected.cloned()
            }
            _ => None,
        }
    }

    fn bind_pattern_locals(
        &self,
        pat: &Pattern,
        scrutinee_ty: Option<&Type>,
        locals: &mut HashMap<String, Type>,
    ) {
        if let Pattern::Variant {
            name,
            binding: Some(b),
        } = pat
        {
            if let Some(pty) = self.variant_payload_ty(scrutinee_ty, name) {
                locals.insert(b.clone(), pty);
            }
        }
    }

    fn infer_block_tail(
        &self,
        stmts: &[Statement],
        locals: &HashMap<String, Type>,
        expected: Option<&Type>,
    ) -> Option<Type> {
        let mut cur = locals.clone();
        for (idx, st) in stmts.iter().enumerate() {
            let is_last = idx + 1 == stmts.len();
            match st {
                Statement::Let { name, ty, value } => {
                    let inferred = ty
                        .clone()
                        .or_else(|| self.infer_expr_type(value, &cur, None));
                    if let Some(t) = inferred {
                        cur.insert(name.clone(), t);
                    }
                }
                Statement::Expr(e) if is_last => {
                    return self.infer_expr_type(e, &cur, expected);
                }
                _ => {}
            }
        }
        None
    }

    fn extract_call_variant(&self, req_expr: &Expr) -> Option<(String, String)> {
        match bare(req_expr) {
            Expr::Typed { expression, .. } => self.extract_call_variant(expression),
            Expr::Variable(v) => {
                let (owner, variant) = v.rsplit_once("::")?;
                self.enums
                    .contains_key(owner)
                    .then(|| (owner.to_owned(), variant.to_owned()))
            }
            Expr::Call { callee, .. } => {
                let Expr::Variable(v) = bare(callee) else {
                    return None;
                };
                let (owner, variant) = v.rsplit_once("::")?;
                self.enums
                    .contains_key(owner)
                    .then(|| (owner.to_owned(), variant.to_owned()))
            }
            _ => None,
        }
    }

    fn resolve_gs_call_reply(
        &self,
        req_expr: &Expr,
        locals: &HashMap<String, Type>,
    ) -> Result<Type> {
        if let Some((enum_name, variant_name)) = self.extract_call_variant(req_expr) {
            if let Some(reply_ty) = self
                .reply_by_variant
                .get(&(enum_name.clone(), variant_name.clone()))
            {
                return Ok(reply_ty.clone());
            }
            return fail(format!(
                "gen_server:call variant `{enum_name}::{variant_name}` is missing a `-> ReplyType` declaration on `enum Call`"
            ));
        }
        if let Some(req_ty) = self.infer_expr_type(req_expr, locals, None) {
            if let Some(entries) = self.replies_by_enum.get(&req_ty.name) {
                if let Some((_, first)) = entries.first() {
                    if entries.iter().all(|(_, r)| r == first) {
                        return Ok(first.clone());
                    }
                }
                return fail(format!(
                    "gen_server:call with dynamic `{}` variable is ambiguous because its variants return distinct reply types; match or construct the specific variant at the call site",
                    req_ty.name
                ));
            }
        }
        fail("gen_server:call could not determine request enum variant or `-> ReplyType` contract")
    }
}

fn fn_calls_stage_reply(stmts: &[Statement]) -> bool {
    find_stage_reply_arg_var(stmts).is_some()
}

fn find_stage_reply_arg_var(stmts: &[Statement]) -> Option<String> {
    for st in stmts {
        if let Statement::Expr(Expr::Call { callee, arguments })
        | Statement::Let {
            value: Expr::Call { callee, arguments },
            ..
        } = st
        {
            if matches!(bare(callee), Expr::Variable(n) if n == ps::PROC_GS_STAGE_REPLY) {
                if let Some(Expr::Variable(v)) = arguments.first().map(bare) {
                    return Some(v.clone());
                }
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Receive Arm Concrete Message Type Inference
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
enum PartialTy {
    Unknown,
    Concrete(Type),
    Tuple(Vec<PartialTy>),
    VecOf(Box<PartialTy>),
    OptionOf(Box<PartialTy>),
    ResultOf(Box<PartialTy>, Box<PartialTy>),
}

impl PartialTy {
    fn is_concrete(&self) -> bool {
        match self {
            Self::Unknown => false,
            Self::Concrete(_) => true,
            Self::Tuple(xs) => xs.iter().all(Self::is_concrete),
            Self::VecOf(x) | Self::OptionOf(x) => x.is_concrete(),
            Self::ResultOf(a, b) => a.is_concrete() && b.is_concrete(),
        }
    }

    fn merge(&mut self, other: PartialTy) {
        match (&mut *self, other) {
            (_, PartialTy::Unknown) => {}
            (PartialTy::Unknown, rhs) => *self = rhs,
            (PartialTy::Tuple(a), PartialTy::Tuple(b)) if a.len() == b.len() => {
                for (x, y) in a.iter_mut().zip(b) {
                    x.merge(y);
                }
            }
            (PartialTy::Tuple(a), PartialTy::Concrete(Type { name, arguments }))
                if name == TUPLE_TYPE && a.len() == arguments.len() =>
            {
                for (x, y) in a.iter_mut().zip(arguments) {
                    x.merge(PartialTy::Concrete(y));
                }
            }
            (PartialTy::Concrete(Type { name, arguments }), PartialTy::Tuple(mut b))
                if name == TUPLE_TYPE && arguments.len() == b.len() =>
            {
                for (x, y) in b.iter_mut().zip(arguments.iter().cloned()) {
                    x.merge(PartialTy::Concrete(y));
                }
                *self = PartialTy::Tuple(b);
            }
            (PartialTy::VecOf(a), PartialTy::VecOf(b))
            | (PartialTy::OptionOf(a), PartialTy::OptionOf(b)) => a.merge(*b),
            (PartialTy::ResultOf(a1, a2), PartialTy::ResultOf(b1, b2)) => {
                a1.merge(*b1);
                a2.merge(*b2);
            }
            (PartialTy::Concrete(cur), PartialTy::Concrete(next)) => {
                // Prefer `u64` if an unconstrained integer literal `i64` meets a concrete `u64` constraint.
                if cur.name == "i64" && next.name == "u64" {
                    *cur = next;
                }
            }
            _ => {}
        }
    }

    fn unify_from_sent(&mut self, sent_types: &[Type]) {
        if self.is_concrete() {
            return;
        }
        match self {
            PartialTy::Unknown => {
                let mut unique: Vec<&Type> = Vec::new();
                for s in sent_types {
                    if !unique.contains(&s) {
                        unique.push(s);
                    }
                }
                if unique.len() == 1 {
                    *self = PartialTy::Concrete(unique[0].clone());
                }
            }
            PartialTy::Tuple(elems) => {
                let arity = elems.len();
                let candidates: Vec<&Type> = sent_types
                    .iter()
                    .filter(|t| t.name == TUPLE_TYPE && t.arguments.len() == arity && Self::tuple_matches(elems, &t.arguments))
                    .collect();
                for idx in 0..arity {
                    if !elems[idx].is_concrete() {
                        let col_types: Vec<Type> =
                            candidates.iter().map(|t| t.arguments[idx].clone()).collect();
                        elems[idx].unify_from_sent(&col_types);
                    }
                }
            }
            PartialTy::VecOf(inner) => {
                let inner_sent: Vec<Type> = sent_types
                    .iter()
                    .filter(|t| t.name == "Vec" && t.arguments.len() == 1)
                    .map(|t| t.arguments[0].clone())
                    .collect();
                inner.unify_from_sent(&inner_sent);
            }
            PartialTy::OptionOf(inner) => {
                let inner_sent: Vec<Type> = sent_types
                    .iter()
                    .filter(|t| t.name == "Option" && t.arguments.len() == 1)
                    .map(|t| t.arguments[0].clone())
                    .collect();
                inner.unify_from_sent(&inner_sent);
            }
            PartialTy::ResultOf(ok_p, err_p) => {
                let oks: Vec<Type> = sent_types
                    .iter()
                    .filter(|t| t.name == "Result" && t.arguments.len() == 2)
                    .map(|t| t.arguments[0].clone())
                    .collect();
                let errs: Vec<Type> = sent_types
                    .iter()
                    .filter(|t| t.name == "Result" && t.arguments.len() == 2)
                    .map(|t| t.arguments[1].clone())
                    .collect();
                ok_p.unify_from_sent(&oks);
                err_p.unify_from_sent(&errs);
            }
            PartialTy::Concrete(_) => {}
        }
    }

    fn tuple_matches(elems: &[PartialTy], concrete_args: &[Type]) -> bool {
        elems.iter().zip(concrete_args).all(|(p, c)| match p {
            PartialTy::Unknown => true,
            PartialTy::Concrete(pt) => {
                pt == c || (pt.name == "i64" && c.name == "u64")
            }
            PartialTy::Tuple(sub) => {
                c.name == TUPLE_TYPE
                    && c.arguments.len() == sub.len()
                    && Self::tuple_matches(sub, &c.arguments)
            }
            _ => true,
        })
    }

    fn try_finalize(self) -> Option<Type> {
        match self {
            PartialTy::Unknown => None,
            PartialTy::Concrete(t) => Some(t),
            PartialTy::Tuple(xs) => Some(Type {
                name: TUPLE_TYPE.into(),
                arguments: xs
                    .into_iter()
                    .map(Self::try_finalize)
                    .collect::<Option<Vec<_>>>()?,
            }),
            PartialTy::VecOf(x) => Some(Type {
                name: "Vec".into(),
                arguments: vec![x.try_finalize()?],
            }),
            PartialTy::OptionOf(x) => Some(Type {
                name: "Option".into(),
                arguments: vec![x.try_finalize()?],
            }),
            PartialTy::ResultOf(a, b) => Some(Type {
                name: "Result".into(),
                arguments: vec![a.try_finalize()?, b.try_finalize()?],
            }),
        }
    }
}

/// Path from the root candidate/message variable (e.g. `[TupleElem(3, 1)]`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum ProjStep {
    TupleElem(usize, usize),
    VecElem,
    OptionPayload,
    ResultOk,
    ResultErr,
}

fn apply_path_constraint(root: &mut PartialTy, path: &[ProjStep], leaf: PartialTy) {
    if path.is_empty() {
        root.merge(leaf);
        return;
    }
    match &path[0] {
        ProjStep::TupleElem(arity, idx) => {
            if !matches!(root, PartialTy::Tuple(v) if v.len() == *arity) {
                let mut init = vec![PartialTy::Unknown; *arity];
                if let PartialTy::Concrete(Type { name, arguments }) = &*root {
                    if name == TUPLE_TYPE && arguments.len() == *arity {
                        init = arguments.iter().cloned().map(PartialTy::Concrete).collect();
                    }
                }
                *root = PartialTy::Tuple(init);
            }
            if let PartialTy::Tuple(elems) = root {
                if let Some(slot) = elems.get_mut(*idx) {
                    apply_path_constraint(slot, &path[1..], leaf);
                }
            }
        }
        ProjStep::VecElem => {
            if !matches!(root, PartialTy::VecOf(_)) {
                *root = PartialTy::VecOf(Box::new(PartialTy::Unknown));
            }
            if let PartialTy::VecOf(inner) = root {
                apply_path_constraint(inner, &path[1..], leaf);
            }
        }
        ProjStep::OptionPayload => {
            if !matches!(root, PartialTy::OptionOf(_)) {
                *root = PartialTy::OptionOf(Box::new(PartialTy::Unknown));
            }
            if let PartialTy::OptionOf(inner) = root {
                apply_path_constraint(inner, &path[1..], leaf);
            }
        }
        ProjStep::ResultOk => {
            if !matches!(root, PartialTy::ResultOf(_, _)) {
                *root =
                    PartialTy::ResultOf(Box::new(PartialTy::Unknown), Box::new(PartialTy::Unknown));
            }
            if let PartialTy::ResultOf(ok_p, _) = root {
                apply_path_constraint(ok_p, &path[1..], leaf);
            }
        }
        ProjStep::ResultErr => {
            if !matches!(root, PartialTy::ResultOf(_, _)) {
                *root =
                    PartialTy::ResultOf(Box::new(PartialTy::Unknown), Box::new(PartialTy::Unknown));
            }
            if let PartialTy::ResultOf(_, err_p) = root {
                apply_path_constraint(err_p, &path[1..], leaf);
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SentMsg {
    lead_atom: Option<String>,
    ty: Type,
}

fn extract_sent_lead_atom(expr: &Expr) -> Option<String> {
    if let Expr::Record { name, fields } = bare(expr) {
        if name == TUPLE_TYPE && !fields.is_empty() {
            let f0 = tuple_field(fields.len(), 0);
            if let Some((_, val)) = fields.iter().find(|(k, _)| *k == f0) {
                if let Expr::Atom(a) = bare(val) {
                    return Some(a.clone());
                }
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn infer_receive_arm_type(
    cand_var: &str,
    test_expr: &Expr,
    msg_var: &str,
    exec_stmts: &[Statement],
    outer_locals: &HashMap<String, Type>,
    expected_arm_ret: Option<&Type>,
    tables: &TypeTables,
    sent_types: &[SentMsg],
) -> Option<Type> {
    let mut root = PartialTy::Unknown;
    let mut paths: HashMap<String, Vec<ProjStep>> = HashMap::new();
    paths.insert(cand_var.to_owned(), Vec::new());
    paths.insert(msg_var.to_owned(), Vec::new());

    let mut special_signal: (Option<(&'static str, usize)>, Option<String>) = (None, None);

    fn resolve_expr_path(
        expr: &Expr,
        paths: &HashMap<String, Vec<ProjStep>>,
    ) -> Option<Vec<ProjStep>> {
        match bare(expr) {
            Expr::Variable(v) => paths.get(v).cloned(),
            Expr::Field { base, name } => {
                let mut p = resolve_expr_path(base, paths)?;
                if let Some(arity) = tuple_arity(name) {
                    for idx in 0..arity {
                        if tuple_field(arity, idx) == *name {
                            p.push(ProjStep::TupleElem(arity, idx));
                            return Some(p);
                        }
                    }
                }
                None
            }
            Expr::Call { callee, arguments } => {
                let Expr::Variable(cname) = bare(callee) else {
                    return None;
                };
                if matches!(
                    cname.as_str(),
                    "clone"
                        | list_patterns::MATCH_SHAPE
                        | list_patterns::MATCH_SUBJECT
                        | list_patterns::SEQUENCE_INPUT
                        | "__cel_list_pattern_case_bind"
                        | "__cel_list_pattern_bind"
                ) && !arguments.is_empty()
                {
                    return resolve_expr_path(&arguments[0], paths);
                }
                if matches!(
                    cname.as_str(),
                    list_patterns::SEQUENCE_ITEM | list_patterns::MATCH_INDEXED_ITEM
                ) && !arguments.is_empty()
                {
                    let mut p = resolve_expr_path(&arguments[0], paths)?;
                    p.push(ProjStep::VecElem);
                    return Some(p);
                }
                if matches!(
                    cname.as_str(),
                    list_patterns::SEQUENCE_TAIL | list_patterns::MATCH_INDEXED_TAIL
                ) && !arguments.is_empty()
                {
                    return resolve_expr_path(&arguments[0], paths);
                }
                None
            }
            _ => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_expr(
        expr: &Expr,
        root: &mut PartialTy,
        paths: &mut HashMap<String, Vec<ProjStep>>,
        outer_locals: &HashMap<String, Type>,
        tables: &TypeTables,
        special_signal: &mut (Option<(&'static str, usize)>, Option<String>),
        expected: Option<&Type>,
    ) {
        match bare(expr) {
            Expr::Variable(v) => {
                if let (Some(exp), Some(path)) = (expected, paths.get(v).cloned()) {
                    if exp.name != VOID_TYPE {
                        apply_path_constraint(root, &path, PartialTy::Concrete(exp.clone()));
                    }
                }
            }
            Expr::Field { base, name } => {
                if let Some(mut path) = resolve_expr_path(base, paths) {
                    if let Some(arity) = tuple_arity(name) {
                        for idx in 0..arity {
                            if tuple_field(arity, idx) == *name {
                                path.push(ProjStep::TupleElem(arity, idx));
                                if let Some(exp) = expected.filter(|e| e.name != VOID_TYPE) {
                                    apply_path_constraint(
                                        root,
                                        &path,
                                        PartialTy::Concrete(exp.clone()),
                                    );
                                } else {
                                    apply_path_constraint(root, &path, PartialTy::Unknown);
                                }
                                break;
                            }
                        }
                    } else {
                        // Named struct field lookup
                        let matching_structs: Vec<&String> = tables
                            .structs
                            .iter()
                            .filter_map(|(sname, fields)| {
                                fields.iter().any(|(fnm, _)| fnm == name).then_some(sname)
                            })
                            .collect();
                        if matching_structs.len() == 1 {
                            apply_path_constraint(
                                root,
                                &path,
                                PartialTy::Concrete(plain(matching_structs[0])),
                            );
                        }
                    }
                }
                scan_expr(
                    base,
                    root,
                    paths,
                    outer_locals,
                    tables,
                    special_signal,
                    None,
                );
            }
            Expr::Call { callee, arguments } => {
                if let Expr::Variable(cname) = bare(callee) {
                    if cname == list_patterns::MATCH_EQUAL && arguments.len() == 2 {
                        if let Some(path) = resolve_expr_path(&arguments[0], paths) {
                            if let Expr::Atom(a) = bare(&arguments[1]) {
                                if matches!(path.as_slice(), [ProjStep::TupleElem(_, 0)])
                                    && special_signal.1.is_none()
                                {
                                    special_signal.1 = Some(a.clone());
                                }
                                if path == vec![ProjStep::TupleElem(3, 0)] && a == "EXIT" {
                                    special_signal.0 = Some(("EXIT", 3));
                                } else if path == vec![ProjStep::TupleElem(4, 0)] && a == "DOWN" {
                                    special_signal.0 = Some(("DOWN", 4));
                                }
                            }
                            if let Some(rhs_ty) =
                                tables.infer_expr_type(&arguments[1], outer_locals, None)
                            {
                                apply_path_constraint(root, &path, PartialTy::Concrete(rhs_ty));
                            }
                        }
                    } else if cname == list_patterns::MATCH_SHAPE && arguments.len() >= 2 {
                        if let Some(path) = resolve_expr_path(&arguments[0], paths) {
                            match bare(&arguments[1]) {
                                Expr::Record { name, fields } if name == TUPLE_TYPE => {
                                    apply_path_constraint(
                                        root,
                                        &path,
                                        PartialTy::Tuple(vec![PartialTy::Unknown; fields.len()]),
                                    );
                                }
                                Expr::Record { name, .. } => {
                                    apply_path_constraint(
                                        root,
                                        &path,
                                        PartialTy::Concrete(plain(name)),
                                    );
                                }
                                Expr::String(s) if s == "Binary" => {
                                    apply_path_constraint(
                                        root,
                                        &path,
                                        PartialTy::Concrete(plain("Binary")),
                                    );
                                }
                                _ => {}
                            }
                        }
                    } else if let Some((param_tys, _)) = tables.fn_sigs.get(cname) {
                        for (arg, pty) in arguments.iter().zip(param_tys) {
                            scan_expr(
                                arg,
                                root,
                                paths,
                                outer_locals,
                                tables,
                                special_signal,
                                Some(pty),
                            );
                        }
                        return;
                    }
                }
                for arg in arguments {
                    scan_expr(arg, root, paths, outer_locals, tables, special_signal, None);
                }
            }
            Expr::Binary {
                operator,
                left,
                right,
            } => {
                if matches!(operator.as_str(), "==" | "!=" | "<" | "<=" | ">" | ">=") {
                    if operator == "==" {
                        if let (Some(lp), Expr::Atom(a)) = (resolve_expr_path(left, paths), bare(right)) {
                            if matches!(lp.as_slice(), [ProjStep::TupleElem(_, 0)])
                                && special_signal.1.is_none()
                            {
                                special_signal.1 = Some(a.clone());
                            }
                        } else if let (Expr::Atom(a), Some(rp)) = (bare(left), resolve_expr_path(right, paths)) {
                            if matches!(rp.as_slice(), [ProjStep::TupleElem(_, 0)])
                                && special_signal.1.is_none()
                            {
                                special_signal.1 = Some(a.clone());
                            }
                        }
                    }
                    if let Some(lp) = resolve_expr_path(left, paths) {
                        if let Some(rt) = tables.infer_expr_type(right, outer_locals, None) {
                            apply_path_constraint(root, &lp, PartialTy::Concrete(rt));
                        }
                    } else if let Some(rp) = resolve_expr_path(right, paths) {
                        if let Some(lt) = tables.infer_expr_type(left, outer_locals, None) {
                            apply_path_constraint(root, &rp, PartialTy::Concrete(lt));
                        }
                    }
                } else if matches!(operator.as_str(), "+" | "-" | "*" | "/" | "%") {
                    let hint = tables
                        .infer_expr_type(left, outer_locals, expected)
                        .or_else(|| tables.infer_expr_type(right, outer_locals, expected))
                        .or_else(|| expected.cloned());
                    scan_expr(
                        left,
                        root,
                        paths,
                        outer_locals,
                        tables,
                        special_signal,
                        hint.as_ref(),
                    );
                    scan_expr(
                        right,
                        root,
                        paths,
                        outer_locals,
                        tables,
                        special_signal,
                        hint.as_ref(),
                    );
                    return;
                }
                scan_expr(left, root, paths, outer_locals, tables, special_signal, None);
                scan_expr(
                    right,
                    root,
                    paths,
                    outer_locals,
                    tables,
                    special_signal,
                    None,
                );
            }
            Expr::Try(t) => {
                let mut b_paths = paths.clone();
                scan_stmts(&t.body, root, &mut b_paths, outer_locals, tables, special_signal, if t.of_matcher.is_some() { None } else { expected });
                if let Some((_, e)) = &t.of_matcher {
                    scan_expr(e, root, paths, outer_locals, tables, special_signal, expected);
                }
                if let Some((_, _, e)) = &t.catch_matcher {
                    scan_expr(e, root, paths, outer_locals, tables, special_signal, expected);
                }
                let mut a_paths = paths.clone();
                scan_stmts(&t.after_body, root, &mut a_paths, outer_locals, tables, special_signal, None);
            }
            Expr::Case { scrutinee, arms } => {
                let s_path = resolve_expr_path(scrutinee, paths);
                scan_expr(
                    scrutinee,
                    root,
                    paths,
                    outer_locals,
                    tables,
                    special_signal,
                    None,
                );
                for arm in arms {
                    let mut arm_paths = paths.clone();
                    if let Some(sp) = &s_path {
                        match &arm.pattern {
                            Pattern::Atom(a) => {
                                if matches!(sp.as_slice(), [ProjStep::TupleElem(_, 0)])
                                    && special_signal.1.is_none()
                                {
                                    special_signal.1 = Some(a.clone());
                                }
                                if *sp == vec![ProjStep::TupleElem(3, 0)] && a == "EXIT" {
                                    special_signal.0 = Some(("EXIT", 3));
                                } else if *sp == vec![ProjStep::TupleElem(4, 0)] && a == "DOWN" {
                                    special_signal.0 = Some(("DOWN", 4));
                                }
                                apply_path_constraint(
                                    root,
                                    sp,
                                    PartialTy::Concrete(plain("atom")),
                                );
                            }
                            Pattern::Bool(_) => {
                                apply_path_constraint(
                                    root,
                                    sp,
                                    PartialTy::Concrete(plain("bool")),
                                );
                            }
                            Pattern::UnsignedInteger(_) => {
                                apply_path_constraint(
                                    root,
                                    sp,
                                    PartialTy::Concrete(plain("u64")),
                                );
                            }
                            Pattern::Integer(_) => {
                                apply_path_constraint(
                                    root,
                                    sp,
                                    PartialTy::Concrete(plain("i64")),
                                );
                            }
                            Pattern::Variant { name, binding } => {
                                if let Some((owner, _)) = name.rsplit_once("::") {
                                    if tables.enums.contains_key(owner) {
                                        apply_path_constraint(
                                            root,
                                            sp,
                                            PartialTy::Concrete(plain(owner)),
                                        );
                                    }
                                } else if name == "Some" {
                                    apply_path_constraint(
                                        root,
                                        sp,
                                        PartialTy::OptionOf(Box::new(PartialTy::Unknown)),
                                    );
                                    if let Some(b) = binding {
                                        let mut sub = sp.clone();
                                        sub.push(ProjStep::OptionPayload);
                                        arm_paths.insert(b.clone(), sub);
                                    }
                                } else if name == "None" {
                                    apply_path_constraint(
                                        root,
                                        sp,
                                        PartialTy::OptionOf(Box::new(PartialTy::Unknown)),
                                    );
                                } else if name == "Ok" {
                                    apply_path_constraint(
                                        root,
                                        sp,
                                        PartialTy::ResultOf(
                                            Box::new(PartialTy::Unknown),
                                            Box::new(PartialTy::Unknown),
                                        ),
                                    );
                                    if let Some(b) = binding {
                                        let mut sub = sp.clone();
                                        sub.push(ProjStep::ResultOk);
                                        arm_paths.insert(b.clone(), sub);
                                    }
                                } else if name == "Err" {
                                    apply_path_constraint(
                                        root,
                                        sp,
                                        PartialTy::ResultOf(
                                            Box::new(PartialTy::Unknown),
                                            Box::new(PartialTy::Unknown),
                                        ),
                                    );
                                    if let Some(b) = binding {
                                        let mut sub = sp.clone();
                                        sub.push(ProjStep::ResultErr);
                                        arm_paths.insert(b.clone(), sub);
                                    }
                                }
                            }
                            Pattern::Wildcard => {}
                        }
                    }
                    scan_stmts(
                        &arm.body,
                        root,
                        &mut arm_paths,
                        outer_locals,
                        tables,
                        special_signal,
                        expected,
                    );
                }
            }
            Expr::Typed { ty, expression } => {
                scan_expr(
                    expression,
                    root,
                    paths,
                    outer_locals,
                    tables,
                    special_signal,
                    Some(ty),
                );
            }
            Expr::Record { name, fields } => {
                for (fname, fval) in fields {
                    let fexp = if name == TUPLE_TYPE {
                        None
                    } else {
                        tables.struct_field_ty(&plain(name), fname)
                    };
                    scan_expr(
                        fval,
                        root,
                        paths,
                        outer_locals,
                        tables,
                        special_signal,
                        fexp.as_ref(),
                    );
                }
            }
            Expr::Array(items) => {
                let elem_exp = expected.and_then(|e| e.arguments.first());
                for item in items {
                    scan_expr(
                        item,
                        root,
                        paths,
                        outer_locals,
                        tables,
                        special_signal,
                        elem_exp,
                    );
                }
            }
            _ => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_stmts(
        stmts: &[Statement],
        root: &mut PartialTy,
        paths: &mut HashMap<String, Vec<ProjStep>>,
        outer_locals: &HashMap<String, Type>,
        tables: &TypeTables,
        special_signal: &mut (Option<(&'static str, usize)>, Option<String>),
        tail_expected: Option<&Type>,
    ) {
        for (idx, st) in stmts.iter().enumerate() {
            let is_last = idx + 1 == stmts.len();
            match st {
                Statement::Let { name, ty, value } => {
                    if let Some(p) = resolve_expr_path(value, paths) {
                        if let Some(explicit) = ty {
                            apply_path_constraint(
                                root,
                                &p,
                                PartialTy::Concrete(explicit.clone()),
                            );
                        }
                        paths.insert(name.clone(), p);
                    }
                    scan_expr(
                        value,
                        root,
                        paths,
                        outer_locals,
                        tables,
                        special_signal,
                        ty.as_ref(),
                    );
                }
                Statement::Expr(e) => {
                    scan_expr(
                        e,
                        root,
                        paths,
                        outer_locals,
                        tables,
                        special_signal,
                        if is_last { tail_expected } else { None },
                    );
                }
                Statement::Return(Some(e)) => {
                    scan_expr(e, root, paths, outer_locals, tables, special_signal, None);
                }
                Statement::Block(b) => {
                    scan_stmts(
                        b,
                        root,
                        paths,
                        outer_locals,
                        tables,
                        special_signal,
                        if is_last { tail_expected } else { None },
                    );
                }
                Statement::If {
                    condition,
                    then_body,
                    else_body,
                } => {
                    scan_expr(
                        condition,
                        root,
                        paths,
                        outer_locals,
                        tables,
                        special_signal,
                        Some(&plain("bool")),
                    );
                    let exp = if is_last { tail_expected } else { None };
                    scan_stmts(
                        then_body,
                        root,
                        &mut paths.clone(),
                        outer_locals,
                        tables,
                        special_signal,
                        exp,
                    );
                    scan_stmts(
                        else_body,
                        root,
                        &mut paths.clone(),
                        outer_locals,
                        tables,
                        special_signal,
                        exp,
                    );
                }
                Statement::Match { scrutinee, arms } => {
                    let s_path = resolve_expr_path(scrutinee, paths);
                    scan_expr(
                        scrutinee,
                        root,
                        paths,
                        outer_locals,
                        tables,
                        special_signal,
                        None,
                    );
                    let exp = if is_last { tail_expected } else { None };
                    for arm in arms {
                        let mut arm_paths = paths.clone();
                        if let Some(sp) = &s_path {
                            if let Pattern::Atom(a) = &arm.pattern {
                                if matches!(sp.as_slice(), [ProjStep::TupleElem(_, 0)])
                                    && special_signal.1.is_none()
                                {
                                    special_signal.1 = Some(a.clone());
                                }
                                apply_path_constraint(
                                    root,
                                    sp,
                                    PartialTy::Concrete(plain("atom")),
                                );
                            } else if let Pattern::Variant { name, .. } = &arm.pattern {
                                if let Some((owner, _)) = name.rsplit_once("::") {
                                    if tables.enums.contains_key(owner) {
                                        apply_path_constraint(
                                            root,
                                            sp,
                                            PartialTy::Concrete(plain(owner)),
                                        );
                                    }
                                }
                            }
                        }
                        scan_stmts(
                            &arm.body,
                            root,
                            &mut arm_paths,
                            outer_locals,
                            tables,
                            special_signal,
                            exp,
                        );
                    }
                }
                Statement::While { condition, body }
                | Statement::For {
                    iterable: condition,
                    body,
                    ..
                } => {
                    scan_expr(
                        condition,
                        root,
                        paths,
                        outer_locals,
                        tables,
                        special_signal,
                        None,
                    );
                    scan_stmts(
                        body,
                        root,
                        &mut paths.clone(),
                        outer_locals,
                        tables,
                        special_signal,
                        None,
                    );
                }
                Statement::Return(None) | Statement::Break | Statement::Continue => {}
            }
        }
    }

    scan_expr(
        test_expr,
        &mut root,
        &mut paths,
        outer_locals,
        tables,
        &mut special_signal,
        Some(&plain("bool")),
    );
    scan_stmts(
        exec_stmts,
        &mut root,
        &mut paths,
        outer_locals,
        tables,
        &mut special_signal,
        expected_arm_ret,
    );

    // Erlang signal tuple defaults:
    // - `{'EXIT', Pid, atom_or_ExitReason}`
    // - `{'DOWN', MonitorRef, Pid, atom_or_ExitReason}`
    let (sig_kind, arm_lead_atom) = special_signal;
    if let Some((sig, arity)) = sig_kind {
        if let PartialTy::Tuple(elems) = &mut root {
            if sig == "EXIT" && arity == 3 && elems.len() == 3 {
                elems[0].merge(PartialTy::Concrete(plain("atom")));
                elems[1].merge(PartialTy::Concrete(plain(ps::PROC_PID_TYPE)));
                if matches!(elems[2], PartialTy::Unknown) {
                    // Default unconstrained reason binding in `{'EXIT', pid, reason}` to `atom`
                    // (matching Erlang `'normal'` / `'killed'` / `'shutdown'`), while preserving
                    // `ExitReason` whenever the user matches `ExitReason::*`!
                    elems[2] = PartialTy::Concrete(plain("atom"));
                }
            } else if sig == "DOWN" && arity == 4 && elems.len() == 4 {
                elems[0].merge(PartialTy::Concrete(plain("atom")));
                elems[1].merge(PartialTy::Concrete(plain(ps::PROC_MONITOR_REF_TYPE)));
                elems[2].merge(PartialTy::Concrete(plain(ps::PROC_PID_TYPE)));
                if matches!(elems[3], PartialTy::Unknown) {
                    elems[3] = PartialTy::Concrete(plain("atom"));
                }
            }
        }
    }
    if let (Some(tag), PartialTy::Tuple(elems)) = (&arm_lead_atom, &mut root) {
        let has_conflicting_sent = sent_types.iter().any(|s| {
            s.lead_atom.as_deref() == Some(tag.as_str())
                && s.ty.name == TUPLE_TYPE
                && s.ty.arguments.len() == elems.len()
        });
        if !has_conflicting_sent {
            match (tag.as_str(), elems.len()) {
                ("tcp", 3) => {
                    elems[0].merge(PartialTy::Concrete(plain("atom")));
                    elems[1].merge(PartialTy::Concrete(plain("u64")));
                    if matches!(elems[2], PartialTy::Unknown) {
                        elems[2] = PartialTy::Concrete(plain("Binary"));
                    }
                }
                ("tcp_error", 3) => {
                    elems[0].merge(PartialTy::Concrete(plain("atom")));
                    elems[1].merge(PartialTy::Concrete(plain("u64")));
                    if matches!(elems[2], PartialTy::Unknown) {
                        elems[2] = PartialTy::Concrete(plain("String"));
                    }
                }
                ("tcp_closed" | "tcp_passive", 2) => {
                    elems[0].merge(PartialTy::Concrete(plain("atom")));
                    elems[1].merge(PartialTy::Concrete(plain("u64")));
                }
                _ => {}
            }
        }
    }

    // Prefer exact Erlang tagged-tuple (`{'tag', ...}`) unification before untagged tuple unification!
    if let (Some(tag), PartialTy::Tuple(elems)) = (&arm_lead_atom, &mut root) {
        let arity = elems.len();
        let tagged_tys: Vec<&Type> = sent_types
            .iter()
            .filter(|s| {
                s.lead_atom.as_deref() == Some(tag.as_str())
                    && s.ty.name == TUPLE_TYPE
                    && s.ty.arguments.len() == arity
                    && PartialTy::tuple_matches(elems, &s.ty.arguments)
            })
            .map(|s| &s.ty)
            .collect();
        if !tagged_tys.is_empty() {
            for idx in 0..arity {
                if !elems[idx].is_concrete() {
                    let col_types: Vec<Type> =
                        tagged_tys.iter().map(|t| t.arguments[idx].clone()).collect();
                    elems[idx].unify_from_sent(&col_types);
                } else if matches!(&elems[idx], PartialTy::Concrete(t) if t.name == "i64")
                    && tagged_tys.iter().all(|t| t.arguments[idx].name == "u64")
                {
                    elems[idx] = PartialTy::Concrete(plain("u64"));
                }
            }
        }
    }

    let all_sent_tys: Vec<Type> = sent_types.iter().map(|s| s.ty.clone()).collect();
    root.unify_from_sent(&all_sent_tys);
    root.try_finalize()
}

/// Pre-monomorphization specialization of non-generic functions so `monomorphize::specialize`
/// has concrete return types for `receive` arms, `gen_server:call`, and C1M process intrinsics.
pub fn pre_monomorphize(program: &mut Program) -> Result<()> {
    post_specialize_stage(program, true)
}

/// Phase 2 (after `callables::prepare` and `monomorphize::specialize`).
pub fn post_specialize(program: &mut Program) -> Result<()> {
    post_specialize_stage(program, false)
}

fn post_specialize_stage(program: &mut Program, retain_meta: bool) -> Result<()> {
    if !retain_meta {
        PROC_LOWER_WARNINGS.with(|w| w.borrow_mut().clear());
    }
    if !has_source_proc_ops(program) && !uses_proc_runtime(program) {
        return Ok(());
    }

    let tables = TypeTables::from_program(program, retain_meta);

    // Pass 1: Gather all concrete message types sent via `PROC_SEND_OP` and `PROC_SEND_AFTER`
    // across concrete functions, so unconstrained wildcard slots in `receive` unify cleanly.
    let mut sent_types: Vec<SentMsg> = Vec::new();
    for item in &program.items {
        if let Item::Function(f) = item {
            if !f.type_params.is_empty() {
                continue;
            }
            let locals: HashMap<String, Type> = f
                .params
                .iter()
                .map(|p| (p.name.clone(), p.ty.clone()))
                .collect();
            collect_sent_types_in_stmts(&f.body, &locals, &tables, &mut sent_types);
        }
    }

    // Pass 2: Specialize every concrete function in `program.items`, emitting monomorphic
    // `is_async: true` declarations for every referenced runtime `__cel_proc_*` operation.
    let mut emitted_sigs: BTreeMap<String, Function> = BTreeMap::new();
    let existing_fns: HashSet<String> = program
        .items
        .iter()
        .filter_map(|i| match i {
            Item::Function(f) => Some(f.name.clone()),
            _ => None,
        })
        .collect();

    let mut register_sig =
        |name: &str, params: Vec<Parameter>, output: Option<Type>| -> String {
            let owned = name.to_owned();
            if !existing_fns.contains(&owned) && !emitted_sigs.contains_key(&owned) {
                emitted_sigs.insert(owned.clone(), async_sig(owned.clone(), params, output));
            }
            owned
        };

    for item in &mut program.items {
        match item {
            Item::Function(f) => {
                if !f.type_params.is_empty() || ps::is_proc_intrinsic(&f.name) {
                    continue;
                }
                let mut locals: HashMap<String, Type> = f
                    .params
                    .iter()
                    .map(|p| (p.name.clone(), p.ty.clone()))
                    .collect();
                let is_handle_call =
                    f.name == "handle_call" || f.name.ends_with("_handle_call");
                specialize_stmts(
                    &mut f.body,
                    &mut locals,
                    f.output.as_ref(),
                    None,
                    is_handle_call,
                    &tables,
                    &sent_types,
                    &mut register_sig,
                )?;
            }
            Item::Actor(a) => {
                let mut state_locals = HashMap::new();
                for h in &mut a.handlers {
                    state_locals.clear();
                    for p in &h.params {
                        state_locals.insert(p.name.clone(), p.ty.clone());
                    }
                    specialize_stmts(
                        &mut h.body,
                        &mut state_locals,
                        h.output.as_ref(),
                        None,
                        false,
                        &tables,
                        &sent_types,
                        &mut register_sig,
                    )?;
                }
            }
        }
    }

    let need_dns_helper = emitted_sigs.contains_key(ps::PROC_DNS_RESOLVE);
    for (_, sig) in emitted_sigs {
        program.items.push(Item::Function(sig));
    }
    if need_dns_helper && !existing_fns.contains("__cel_dns_resolve_vec") {
        let helper_src = r#"
            cel_dns_resolve_vec_tmp(host: String, port: u64, timeout_ms: u64): Result<Vec<String>, String> ->
                raw_res: Result<Binary, String> = cel_proc_dns_resolve_tmp(host, port, timeout_ms),
                raw = raw_res?,
                out: Vec<String> = vec_new(),
                n = len(raw),
                start: u64 = 0,
                i: u64 = 0,
                while i < n {
                    if raw[i] == 10 -> begin
                        if i > start -> begin
                            case std::text::decode_utf8(binary_slice(raw, start, i)) of
                                Ok(s) -> vec_push(out, s);
                                Err(_) -> begin end
                            end
                        end end,
                        start = i + 1
                    end end,
                    i += 1
                },
                if n > start -> begin
                    case std::text::decode_utf8(binary_slice(raw, start, n)) of
                        Ok(s) -> vec_push(out, s);
                        Err(_) -> begin end
                    end
                end end,
                Ok(out).
        "#;
        let mut parsed = celc_parser::parse(helper_src)
            .expect("valid __cel_dns_resolve_vec helper syntax");
        if let Some(Item::Function(f)) = parsed.items.first_mut() {
            f.name = "__cel_dns_resolve_vec".into();
            if let Some(Statement::Let { value: Expr::Call { callee, .. }, .. }) = f.body.first_mut() {
                **callee = Expr::Variable(ps::PROC_DNS_RESOLVE.into());
            }
        }
        program.items.append(&mut parsed.items);
    }

    if !retain_meta {
        eliminate_self_tail_recursion(program);
    }

    Ok(())
}

fn collect_sent_types_in_stmts(
    stmts: &[Statement],
    parent_locals: &HashMap<String, Type>,
    tables: &TypeTables,
    out: &mut Vec<SentMsg>,
) {
    let mut locals = parent_locals.clone();
    for st in stmts {
        match st {
            Statement::Let { name, ty, value } => {
                collect_sent_types_in_expr(value, &locals, tables, out);
                if let Some(t) = ty
                    .clone()
                    .or_else(|| tables.infer_expr_type(value, &locals, None))
                {
                    locals.insert(name.clone(), t);
                }
            }
            Statement::Expr(e) | Statement::Return(Some(e)) => {
                collect_sent_types_in_expr(e, &locals, tables, out);
            }
            Statement::Block(b) => collect_sent_types_in_stmts(b, &locals, tables, out),
            Statement::If {
                condition,
                then_body,
                else_body,
            } => {
                collect_sent_types_in_expr(condition, &locals, tables, out);
                collect_sent_types_in_stmts(then_body, &locals, tables, out);
                collect_sent_types_in_stmts(else_body, &locals, tables, out);
            }
            Statement::While { condition, body }
            | Statement::For {
                iterable: condition,
                body,
                ..
            } => {
                collect_sent_types_in_expr(condition, &locals, tables, out);
                collect_sent_types_in_stmts(body, &locals, tables, out);
            }
            Statement::Match { scrutinee, arms } => {
                let sty = tables.infer_expr_type(scrutinee, &locals, None);
                collect_sent_types_in_expr(scrutinee, &locals, tables, out);
                for arm in arms {
                    let mut arm_locals = locals.clone();
                    tables.bind_pattern_locals(&arm.pattern, sty.as_ref(), &mut arm_locals);
                    collect_sent_types_in_stmts(&arm.body, &arm_locals, tables, out);
                }
            }
            Statement::Return(None) | Statement::Break | Statement::Continue => {}
        }
    }
}

fn collect_sent_types_in_expr(
    expr: &Expr,
    locals: &HashMap<String, Type>,
    tables: &TypeTables,
    out: &mut Vec<SentMsg>,
) {
    match expr {
        Expr::Call { callee, arguments } => {
            if let Expr::Variable(name) = bare(callee) {
                if (name == ps::PROC_SEND_OP
                    || name.ends_with("_std_7_process__send")
                    || name.starts_with(SEND_SPEC_PREFIX))
                    && arguments.len() == 2
                {
                    if let Some(mty) = tables.infer_expr_type(&arguments[1], locals, None) {
                        let entry = SentMsg {
                            lead_atom: extract_sent_lead_atom(&arguments[1]),
                            ty: mty,
                        };
                        if !out.contains(&entry) {
                            out.push(entry);
                        }
                    }
                } else if (name == ps::PROC_SEND_AFTER
                    || name.ends_with("_std_5_timer__send_after")
                    || name.starts_with(SEND_AFTER_SPEC_PREFIX))
                    && arguments.len() == 3
                {
                    if let Some(mty) = tables.infer_expr_type(&arguments[2], locals, None) {
                        let entry = SentMsg {
                            lead_atom: extract_sent_lead_atom(&arguments[2]),
                            ty: mty,
                        };
                        if !out.contains(&entry) {
                            out.push(entry);
                        }
                    }
                }
            }
            collect_sent_types_in_expr(callee, locals, tables, out);
            for a in arguments {
                collect_sent_types_in_expr(a, locals, tables, out);
            }
        }
        Expr::Try(t) => {
            let mut b_loc = locals.clone();
            collect_sent_types_in_stmts(&t.body, &b_loc, tables, out);
            if let Some((s, e)) = &t.of_matcher {
                let mut of_loc = locals.clone();
                if let Some(bt) = tables.infer_block_tail(&t.body, locals, None) {
                    of_loc.insert(s.clone(), bt);
                }
                collect_sent_types_in_expr(e, &of_loc, tables, out);
            }
            if let Some((s, ht, e)) = &t.catch_matcher {
                let mut c_loc = locals.clone();
                let mut args = vec![plain("atom"), plain("atom")];
                if *ht {
                    args.push(plain("String"));
                }
                c_loc.insert(s.clone(), Type { name: celc_parser::TUPLE_TYPE.into(), arguments: args });
                collect_sent_types_in_expr(e, &c_loc, tables, out);
            }
            collect_sent_types_in_stmts(&t.after_body, locals, tables, out);
            let _ = &mut b_loc;
        }
        Expr::Case { scrutinee, arms } => {
            let sty = tables.infer_expr_type(scrutinee, locals, None);
            collect_sent_types_in_expr(scrutinee, locals, tables, out);
            for arm in arms {
                let mut arm_locals = locals.clone();
                tables.bind_pattern_locals(&arm.pattern, sty.as_ref(), &mut arm_locals);
                collect_sent_types_in_stmts(&arm.body, &arm_locals, tables, out);
            }
        }
        Expr::Typed { expression, .. }
        | Expr::Group(expression)
        | Expr::Unary {
            operand: expression,
            ..
        }
        | Expr::Field {
            base: expression, ..
        } => collect_sent_types_in_expr(expression, locals, tables, out),
        Expr::Binary { left, right, .. }
        | Expr::Index {
            base: left,
            index: right,
        } => {
            collect_sent_types_in_expr(left, locals, tables, out);
            collect_sent_types_in_expr(right, locals, tables, out);
        }
        Expr::Record { fields, .. } => {
            for (_, v) in fields {
                collect_sent_types_in_expr(v, locals, tables, out);
            }
        }
        Expr::Array(xs) => {
            for x in xs {
                collect_sent_types_in_expr(x, locals, tables, out);
            }
        }
        Expr::Slice { base, start, end } => {
            collect_sent_types_in_expr(base, locals, tables, out);
            if let Some(s) = start {
                collect_sent_types_in_expr(s, locals, tables, out);
            }
            if let Some(e) = end {
                collect_sent_types_in_expr(e, locals, tables, out);
            }
        }
        _ => {}
    }
}

/// Detect and specialize a `mailbox_receive_expression` scoped block (either `Expr::Case` or statement-lowered `Statement::Match`).
fn try_pre_resolve_receive_block(
    expr: &mut Expr,
    locals: &HashMap<String, Type>,
    expected_ret: Option<&Type>,
    tables: &TypeTables,
    sent_types: &[SentMsg],
    arm_types_out: &mut HashMap<String, Type>,
) -> Result<()> {
    let Expr::Case { scrutinee, arms } = expr else {
        return Ok(());
    };
    let Some([MatchArm {
        pattern: Pattern::Wildcard,
        body: stmts,
    }]) = matches!(scrutinee.as_ref(), Expr::Boolean(true)).then_some(arms.as_mut_slice())
    else {
        return Ok(());
    };
    try_pre_resolve_receive_stmts(stmts, locals, expected_ret, tables, sent_types, arm_types_out)
}

fn try_pre_resolve_receive_match_stmt(
    scrutinee: &Expr,
    arms: &mut [MatchArm],
    locals: &HashMap<String, Type>,
    expected_ret: Option<&Type>,
    tables: &TypeTables,
    sent_types: &[SentMsg],
    arm_types_out: &mut HashMap<String, Type>,
) -> Result<()> {
    if matches!(scrutinee, Expr::Boolean(true)) {
        if let [MatchArm {
            pattern: Pattern::Wildcard,
            body: stmts,
        }] = arms
        {
            return try_pre_resolve_receive_stmts(
                stmts,
                locals,
                expected_ret,
                tables,
                sent_types,
                arm_types_out,
            );
        }
    }
    Ok(())
}

fn expr_contains_false_branch(expr: &Expr) -> bool {
    match expr {
        Expr::Boolean(b) => !*b,
        Expr::Group(inner) | Expr::Typed { expression: inner, .. } | Expr::Field { base: inner, .. } => {
            expr_contains_false_branch(inner)
        }
        Expr::Case { scrutinee, arms } => {
            expr_contains_false_branch(scrutinee)
                || arms.is_empty()
                || arms.iter().any(|a| {
                    !matches!(a.pattern, Pattern::Wildcard)
                        || a.body.is_empty()
                        || a.body.iter().any(stmt_contains_false_branch)
                })
        }
        Expr::Variable(_) => false,
        _ => true,
    }
}

fn stmt_contains_false_branch(st: &Statement) -> bool {
    match st {
        Statement::Let { .. } => false,
        Statement::Expr(e) | Statement::Return(Some(e)) => expr_contains_false_branch(e),
        Statement::Block(inner) => inner.is_empty() || inner.iter().any(stmt_contains_false_branch),
        _ => true,
    }
}

fn extract_post_case_mut(st: &mut Statement) -> Option<(&mut Expr, &mut Vec<MatchArm>)> {
    match st {
        Statement::Expr(Expr::Case { scrutinee, arms })
        | Statement::Return(Some(Expr::Case { scrutinee, arms })) => Some((scrutinee.as_mut(), arms)),
        Statement::Match { scrutinee, arms } => Some((scrutinee, arms)),
        Statement::Block(inner) => inner.first_mut().and_then(extract_post_case_mut),
        _ => None,
    }
}

fn try_pre_resolve_receive_stmts(
    stmts: &mut Vec<Statement>,
    locals: &HashMap<String, Type>,
    expected_ret: Option<&Type>,
    tables: &TypeTables,
    sent_types: &[SentMsg],
    arm_types_out: &mut HashMap<String, Type>,
) -> Result<()> {
    if stmts.len() < 4 {
        return Ok(());
    }
    let is_recv_rewind = matches!(
        &stmts[1],
        Statement::Expr(Expr::Call { callee, .. })
            if matches!(bare(callee), Expr::Variable(n) if n == ps::PROC_RECV_REWIND)
    );
    if !is_recv_rewind {
        return Ok(());
    }

    // Collect `(arm_uid, cand_var, test_expr)` from the scanner `while` loop (`stmts[3]`)
    let mut test_map: HashMap<String, (String, Expr)> = HashMap::new();
    if let Statement::While { body, .. } = &stmts[3] {
        for lst in body {
            if let Statement::If { then_body, .. } = lst {
                if let Some(Statement::Match {
                    scrutinee:
                        Expr::Call {
                            callee,
                            arguments: peek_args,
                        },
                    arms: peek_arms,
                }) = then_body.first()
                {
                    if matches!(bare(callee), Expr::Variable(n) if n == ps::PROC_RECV_TRY_PEEK)
                        && peek_args.len() == 2
                    {
                        if let Expr::String(uid) = &peek_args[1] {
                            if let Some(MatchArm {
                                pattern:
                                    Pattern::Variant {
                                        binding: Some(cand_var),
                                        ..
                                    },
                                body: some_body,
                            }) = peek_arms.first()
                            {
                                if let Some(Statement::If { condition, .. }) = some_body.first() {
                                    test_map.insert(
                                        uid.clone(),
                                        (cand_var.clone(), condition.clone()),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    fn extract_post_arms_mut(st: &mut Statement) -> Option<&mut Vec<MatchArm>> {
        match st {
            Statement::Expr(Expr::Case { arms, .. })
            | Statement::Return(Some(Expr::Case { arms, .. }))
            | Statement::Match { arms, .. } => Some(arms),
            Statement::Block(inner) => inner.first_mut().and_then(extract_post_arms_mut),
            _ => None,
        }
    }

    // Inspect post-loop `Expr::Case` / `Return(Case)` / `Block` (`stmts[4]`) to pair each `arm_uid` with `(msg_var, explicit_ty, exec_stmts)`.
    if let Some(post_arms) = stmts.get_mut(4).and_then(extract_post_arms_mut)
    {
        for post_arm in post_arms.iter_mut() {
            if let Some(Statement::Let {
                name: msg_var,
                ty: explicit_ty,
                value: Expr::Call { callee, arguments },
            }) = post_arm.body.first()
            {
                if matches!(bare(callee), Expr::Variable(n) if n == ps::PROC_RECV_TAKE)
                    && arguments.len() == 1
                {
                    if let Expr::String(uid) = &arguments[0] {
                        let uid = uid.clone();
                        let msg_var_owned = msg_var.clone();
                        let user_bind_name = post_arm
                            .body
                            .get(1)
                            .and_then(|st| match st {
                                Statement::Let {
                                    name,
                                    value: Expr::Variable(src),
                                    ..
                                } if src == &msg_var_owned => Some(name.clone()),
                                _ => None,
                            })
                            .unwrap_or_else(|| msg_var_owned.clone());
                        let resolved_opt = if let Some(exp) = explicit_ty.clone() {
                            Some(exp)
                        } else if let Some((cand_var, test_expr)) = test_map.get(&uid) {
                            infer_receive_arm_type(
                                cand_var,
                                test_expr,
                                &msg_var_owned,
                                &post_arm.body[1..],
                                locals,
                                expected_ret,
                                tables,
                                sent_types,
                            )
                        } else {
                            None
                        };
                        match resolved_opt {
                            Some(resolved_ty) => {
                                if let Some(Statement::Let { ty, .. }) = post_arm.body.first_mut() {
                                    *ty = Some(resolved_ty.clone());
                                }
                                arm_types_out.insert(uid, resolved_ty);
                            }
                            None if tables.retain_meta => {
                                // Defer unresolved receive arm until post_specialize after generic monomorphization.
                            }
                            None => {
                                return fail(format!(
                                    "{E_AMBIGUOUS_RECV_TYPE}: cannot uniquely infer static message type for receive arm `{user_bind_name}`; add an explicit `: Type` annotation or use `_` / `_unused` to discard"
                                ));
                            }
                        }
                    }
                }
            }
        }
    }

    // Fuse single-arm guardless unpinned exhaustive `receive` into 1 host call (`PROC_RECV_WAIT_TAKE[_OPT]`):
    // eliminates 4 redundant host calls per hop (`RecvRewind` + `RecvWait` + `RecvTryPeek` + `RecvTake`)
    // and 3 live temporaries (`timeout_var`, `chosen_var`, `tag_var`) on parked processes!
    if stmts.len() == 5 && test_map.len() == 1 {
        let unpinned = match &stmts[1] {
            Statement::Expr(Expr::Call { callee, arguments })
                if matches!(bare(callee), Expr::Variable(n) if n == ps::PROC_RECV_REWIND)
                    && arguments.len() == 1 =>
            {
                match bare(&arguments[0]) {
                    Expr::UnsignedInteger(0) => true,
                    Expr::Call {
                        callee: mc,
                        arguments: margs,
                    } => {
                        margs.is_empty()
                            && matches!(bare(mc), Expr::Variable(mn) if mn == ps::PROC_MARK_REF)
                    }
                    _ => false,
                }
            }
            _ => false,
        };
        let no_discard_in_loop = match &stmts[3] {
            Statement::While { body, .. } => {
                // `loop_body` has: [Let tag_var, (optional If tag==0), Ifarm0, If skip] => len 3 (no after) or 4 (with after)
                body.len() <= 4
            }
            _ => false,
        };
        let timeout_init_opt = match &stmts[0] {
            Statement::Let { value, .. } => Some(value.clone()),
            _ => None,
        };
        if unpinned && no_discard_in_loop {
            if let Some(timeout_init) = timeout_init_opt {
                let fuse_uid_opt = test_map
                    .iter()
                    .next()
                    .filter(|(_, (_, cond))| !expr_contains_false_branch(cond))
                    .map(|(u, _)| u.clone());
                if let Some(uid) = fuse_uid_opt {
                    if let Some(resolved_ty) = arm_types_out.get(&uid).cloned() {
                        let is_inf = match bare(&timeout_init) {
                            Expr::UnsignedInteger(u64::MAX) => true,
                            Expr::Call { callee: tc, arguments: targs }
                                if matches!(bare(tc), Expr::Variable(tn) if tn == ps::PROC_TIMEOUT_MS)
                                    && targs.len() == 1 =>
                            {
                                matches!(bare(&targs[0]), Expr::Atom(a) if a == "infinity")
                            }
                            _ => false,
                        };
                        let mut fused = false;
                        if let Some((scrutinee, post_arms)) = extract_post_case_mut(&mut stmts[4]) {
                            if is_inf && post_arms.len() == 1 {
                                if let Some(Statement::Let {
                                    value: Expr::Call { callee, arguments },
                                    ..
                                }) = post_arms[0].body.first_mut()
                                {
                                    if matches!(bare(callee), Expr::Variable(n) if n == ps::PROC_RECV_TAKE)
                                        && arguments.len() == 1
                                    {
                                        **callee = Expr::Variable(ps::PROC_RECV_WAIT_TAKE.into());
                                        *scrutinee = Expr::Boolean(true);
                                        post_arms[0].pattern = Pattern::Wildcard;
                                        fused = true;
                                    }
                                }
                            } else if !is_inf && post_arms.len() == 2 {
                                let first_is_arm1 = matches!(post_arms[0].pattern, Pattern::UnsignedInteger(1));
                                let second_is_wild = matches!(post_arms[1].pattern, Pattern::Wildcard);
                                let has_take = matches!(
                                    post_arms[0].body.first(),
                                    Some(Statement::Let {
                                        value: Expr::Call { callee, arguments },
                                        ..
                                    }) if matches!(bare(callee), Expr::Variable(n) if n == ps::PROC_RECV_TAKE)
                                        && arguments.len() == 1
                                );
                                if first_is_arm1 && second_is_wild && has_take {
                                    let _ = resolved_ty;
                                    let opt_bind = "__cel_recv_opt_val".to_owned();
                                    post_arms[0].pattern = Pattern::Variant {
                                        name: "Some".into(),
                                        binding: Some(opt_bind.clone()),
                                    };
                                    if let Some(Statement::Let { value, .. }) =
                                        post_arms[0].body.first_mut()
                                    {
                                        *value = Expr::Variable(opt_bind);
                                    }
                                    *scrutinee = mk_call(
                                        ps::PROC_RECV_WAIT_TAKE_OPT,
                                        vec![timeout_init, Expr::String(uid)],
                                    );
                                    fused = true;
                                }
                            }
                        }
                        if fused {
                            stmts.drain(0..4);
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn specialize_stmts(
    stmts: &mut [Statement],
    locals: &mut HashMap<String, Type>,
    fn_ret_ty: Option<&Type>,
    active_call_reply: Option<(&str, &str, &Type)>,
    is_handle_call: bool,
    tables: &TypeTables,
    sent_types: &[SentMsg],
    register_sig: &mut impl FnMut(&str, Vec<Parameter>, Option<Type>) -> String,
) -> Result<()> {
    let mut arm_types: HashMap<String, Type> = HashMap::new();
    let len = stmts.len();
    for (idx, st) in stmts.iter_mut().enumerate() {
        let is_last = idx + 1 == len;
        let tail_exp = if is_last { fn_ret_ty } else { None };
        match st {
            Statement::Let { name, ty, value } => {
                specialize_expr(
                    value,
                    locals,
                    ty.as_ref(),
                    active_call_reply,
                    is_handle_call,
                    tables,
                    sent_types,
                    &mut arm_types,
                    register_sig,
                )?;
                let resolved = ty
                    .clone()
                    .or_else(|| tables.infer_expr_type(value, locals, None));
                if let Some(t) = resolved {
                    locals.insert(name.clone(), t);
                }
            }
            Statement::Expr(e) => {
                specialize_expr(
                    e,
                    locals,
                    tail_exp,
                    active_call_reply,
                    is_handle_call,
                    tables,
                    sent_types,
                    &mut arm_types,
                    register_sig,
                )?;
            }
            Statement::Return(Some(e)) => {
                specialize_expr(
                    e,
                    locals,
                    fn_ret_ty,
                    active_call_reply,
                    is_handle_call,
                    tables,
                    sent_types,
                    &mut arm_types,
                    register_sig,
                )?;
            }
            Statement::Block(b) => {
                let mut inner = locals.clone();
                specialize_stmts(
                    b,
                    &mut inner,
                    tail_exp,
                    active_call_reply,
                    is_handle_call,
                    tables,
                    sent_types,
                    register_sig,
                )?;
            }
            Statement::If {
                condition,
                then_body,
                else_body,
            } => {
                specialize_expr(
                    condition,
                    locals,
                    Some(&plain("bool")),
                    active_call_reply,
                    is_handle_call,
                    tables,
                    sent_types,
                    &mut arm_types,
                    register_sig,
                )?;
                let mut t_loc = locals.clone();
                specialize_stmts(
                    then_body,
                    &mut t_loc,
                    tail_exp,
                    active_call_reply,
                    is_handle_call,
                    tables,
                    sent_types,
                    register_sig,
                )?;
                let mut e_loc = locals.clone();
                specialize_stmts(
                    else_body,
                    &mut e_loc,
                    tail_exp,
                    active_call_reply,
                    is_handle_call,
                    tables,
                    sent_types,
                    register_sig,
                )?;
            }
            Statement::While { condition, body } => {
                specialize_expr(
                    condition,
                    locals,
                    Some(&plain("bool")),
                    active_call_reply,
                    is_handle_call,
                    tables,
                    sent_types,
                    &mut arm_types,
                    register_sig,
                )?;
                let mut b_loc = locals.clone();
                specialize_stmts(
                    body,
                    &mut b_loc,
                    None,
                    active_call_reply,
                    is_handle_call,
                    tables,
                    sent_types,
                    register_sig,
                )?;
            }
            Statement::For {
                name,
                iterable,
                body,
            } => {
                specialize_expr(
                    iterable,
                    locals,
                    None,
                    active_call_reply,
                    is_handle_call,
                    tables,
                    sent_types,
                    &mut arm_types,
                    register_sig,
                )?;
                let mut b_loc = locals.clone();
                if let Some(ity) = tables.infer_expr_type(iterable, locals, None) {
                    if let Some(elem) = ity.arguments.first() {
                        b_loc.insert(name.clone(), elem.clone());
                    }
                }
                specialize_stmts(
                    body,
                    &mut b_loc,
                    None,
                    active_call_reply,
                    is_handle_call,
                    tables,
                    sent_types,
                    register_sig,
                )?;
            }
            Statement::Match { scrutinee, arms } => {
                try_pre_resolve_receive_match_stmt(
                    scrutinee,
                    arms,
                    locals,
                    tail_exp,
                    tables,
                    sent_types,
                    &mut arm_types,
                )?;
                specialize_expr(
                    scrutinee,
                    locals,
                    None,
                    active_call_reply,
                    is_handle_call,
                    tables,
                    sent_types,
                    &mut arm_types,
                    register_sig,
                )?;
                let sty = tables.infer_expr_type(scrutinee, locals, None);
                for arm in arms {
                    let mut arm_loc = locals.clone();
                    tables.bind_pattern_locals(&arm.pattern, sty.as_ref(), &mut arm_loc);
                    let branch_reply = if is_handle_call {
                        resolve_branch_call_reply(&arm.pattern, tables).or(active_call_reply)
                    } else {
                        active_call_reply
                    };
                    specialize_stmts_with_arms(
                        &mut arm.body,
                        &mut arm_loc,
                        tail_exp,
                        branch_reply,
                        is_handle_call,
                        tables,
                        sent_types,
                        &mut arm_types,
                        register_sig,
                    )?;
                }
            }
            Statement::Return(None) | Statement::Break | Statement::Continue => {}
        }
    }
    Ok(())
}

fn resolve_branch_call_reply<'a>(
    pat: &Pattern,
    tables: &'a TypeTables,
) -> Option<(&'a str, &'a str, &'a Type)> {
    let Pattern::Variant { name, .. } = pat else {
        return None;
    };
    let (owner, variant) = name.rsplit_once("::")?;
    let ((k_enum, k_var), reply_ty) = tables
        .reply_by_variant
        .get_key_value(&(owner.to_owned(), variant.to_owned()))?;
    Some((k_enum.as_str(), k_var.as_str(), reply_ty))
}

#[allow(clippy::too_many_arguments)]
fn specialize_expr(
    expr: &mut Expr,
    locals: &HashMap<String, Type>,
    expected: Option<&Type>,
    active_call_reply: Option<(&str, &str, &Type)>,
    is_handle_call: bool,
    tables: &TypeTables,
    sent_types: &[SentMsg],
    arm_types: &mut HashMap<String, Type>,
    register_sig: &mut impl FnMut(&str, Vec<Parameter>, Option<Type>) -> String,
) -> Result<()> {
    try_pre_resolve_receive_block(expr, locals, expected, tables, sent_types, arm_types)?;

    match expr {
        Expr::Group(inner) => specialize_expr(
            inner,
            locals,
            expected,
            active_call_reply,
            is_handle_call,
            tables,
            sent_types,
            arm_types,
            register_sig,
        ),
        Expr::Typed { ty, expression } => specialize_expr(
            expression,
            locals,
            Some(ty),
            active_call_reply,
            is_handle_call,
            tables,
            sent_types,
            arm_types,
            register_sig,
        ),
        Expr::Try(t) => {
            let body_ty = tables.infer_block_tail(&t.body, locals, if t.of_matcher.is_some() { None } else { expected });
            let mut b_loc = locals.clone();
            specialize_stmts_with_arms(
                &mut t.body,
                &mut b_loc,
                if t.of_matcher.is_some() { None } else { expected },
                active_call_reply,
                is_handle_call,
                tables,
                sent_types,
                arm_types,
                register_sig,
            )?;
            if let Some((s, e)) = &mut t.of_matcher {
                let mut of_loc = locals.clone();
                if let Some(bt) = body_ty {
                    of_loc.insert(s.clone(), bt);
                }
                specialize_expr(
                    e,
                    &of_loc,
                    expected,
                    active_call_reply,
                    is_handle_call,
                    tables,
                    sent_types,
                    arm_types,
                    register_sig,
                )?;
            }
            if let Some((s, ht, e)) = &mut t.catch_matcher {
                let mut c_loc = locals.clone();
                let mut args = vec![plain("atom"), plain("atom")];
                if *ht {
                    args.push(plain("String"));
                }
                c_loc.insert(s.clone(), Type { name: celc_parser::TUPLE_TYPE.into(), arguments: args });
                specialize_expr(
                    e,
                    &c_loc,
                    expected,
                    active_call_reply,
                    is_handle_call,
                    tables,
                    sent_types,
                    arm_types,
                    register_sig,
                )?;
            }
            let mut a_loc = locals.clone();
            specialize_stmts_with_arms(
                &mut t.after_body,
                &mut a_loc,
                None,
                active_call_reply,
                is_handle_call,
                tables,
                sent_types,
                arm_types,
                register_sig,
            )?;
            Ok(())
        }
        Expr::Case { scrutinee, arms } => {
            specialize_expr(
                scrutinee,
                locals,
                None,
                active_call_reply,
                is_handle_call,
                tables,
                sent_types,
                arm_types,
                register_sig,
            )?;
            let sty = tables.infer_expr_type(scrutinee, locals, None);
            for arm in arms {
                let mut arm_loc = locals.clone();
                tables.bind_pattern_locals(&arm.pattern, sty.as_ref(), &mut arm_loc);
                let branch_reply = if is_handle_call {
                    resolve_branch_call_reply(&arm.pattern, tables).or(active_call_reply)
                } else {
                    active_call_reply
                };
                // Thread `arm_types` down for `unconditional_block` receive expansions!
                specialize_stmts_with_arms(
                    &mut arm.body,
                    &mut arm_loc,
                    expected,
                    branch_reply,
                    is_handle_call,
                    tables,
                    sent_types,
                    arm_types,
                    register_sig,
                )?;
            }
            Ok(())
        }
        Expr::Call { callee, arguments } => {
            specialize_expr(
                callee,
                locals,
                None,
                active_call_reply,
                is_handle_call,
                tables,
                sent_types,
                arm_types,
                register_sig,
            )?;
            let callee_name = celc_parser::runtime_primitives::direct_callee(callee)
                .map(str::to_owned);
            let param_hints: Option<Vec<Type>> = callee_name
                .as_ref()
                .and_then(|n| tables.fn_sigs.get(n).map(|(p, _)| p.clone()));
            for (i, arg) in arguments.iter_mut().enumerate() {
                let hint = param_hints.as_ref().and_then(|v| v.get(i));
                specialize_expr(
                    arg,
                    locals,
                    hint,
                    active_call_reply,
                    is_handle_call,
                    tables,
                    sent_types,
                    arm_types,
                    register_sig,
                )?;
            }

            let Some(name) = callee_name else {
                return Ok(());
            };

            // Static server-side validation on `gen_server:reply*` / `stop_reply` helpers inside `handle_call`
            // (both pre-monomorphization generic templates and post-monomorphization specialized helpers)!
            if let Some((c_enum, c_var, exp_reply)) = active_call_reply {
                let actual_opt = tables
                    .stage_reply_helpers
                    .get(&name)
                    .cloned()
                    .or_else(|| {
                        let idx = *tables.generic_stage_reply_arg_idx.get(&name)?;
                        let arg = arguments.get(idx)?;
                        tables.infer_expr_type(arg, locals, Some(exp_reply))
                    });
                if let Some(actual_reply) = actual_opt {
                    if &actual_reply != exp_reply {
                        return fail(format!(
                            "gen_server handle_call branch `{c_enum}::{c_var}` declared reply type `{}`, but replied with `{}`",
                            type_key(exp_reply),
                            type_key(&actual_reply)
                        ));
                    }
                }
            }

            if !ps::is_proc_intrinsic(&name) {
                if !tables.retain_meta {
                    try_specialize_proc_tcp_call(&name, callee, arguments, register_sig);
                }
                return Ok(());
            }

            match name.as_str() {
                // ---- Zero-overhead inline AST lowerings ----
                ps::PROC_PID_TO_U64 => {
                    let pid_expr = arguments.pop().unwrap();
                    *expr = Expr::Field {
                        base: Box::new(pid_expr),
                        name: "__cel_proc_raw".into(),
                    };
                }
                ps::PROC_U64_TO_PID => {
                    let raw_expr = arguments.pop().unwrap();
                    *expr = Expr::Record {
                        name: ps::PROC_PID_TYPE.into(),
                        fields: vec![("__cel_proc_raw".into(), raw_expr)],
                    };
                }
                ps::PROC_TREF_TO_U64 => {
                    let tref_expr = arguments.pop().unwrap();
                    *expr = Expr::Field {
                        base: Box::new(tref_expr),
                        name: "__cel_proc_raw".into(),
                    };
                }
                ps::PROC_U64_TO_TREF => {
                    let raw_expr = arguments.pop().unwrap();
                    *expr = Expr::Record {
                        name: ps::PROC_TIMER_REF_TYPE.into(),
                        fields: vec![("__cel_proc_raw".into(), raw_expr)],
                    };
                }
                ps::PROC_MARK_REF => {
                    if let Some(pinned) = arguments.first() {
                        let pty = tables.infer_expr_type(pinned, locals, None);
                        if !tables.retain_meta {
                            if let Some(t) = &pty {
                                if matches!(t.name.as_str(), "Vec" | "Map" | "String" | "Binary") {
                                    push_proc_lower_warning(format!(
                                        "{W_PERF_PIN_HEAP_SCAN}: pinned receive expression of dynamic heap type `{}` disables O(1) recv_marks bookmark and performs deep heap comparison",
                                        type_key(t)
                                    ));
                                }
                            }
                        }
                        if tables.has_local_ref_struct && pty.as_ref().is_some_and(|t| t.name == REF_TYPE) {
                            let pinned = arguments.pop().unwrap();
                            *expr = Expr::Field {
                                base: Box::new(pinned),
                                name: "__cel_local_serial".into(),
                            };
                        } else if !tables.retain_meta {
                            *expr = Expr::UnsignedInteger(0);
                        }
                    } else {
                        *expr = Expr::UnsignedInteger(0);
                    }
                }
                ps::PROC_TIMEOUT_MS => {
                    let t_arg = arguments.pop().unwrap();
                    *expr = lower_timeout_expr(t_arg, locals, tables, register_sig)?;
                }
                ps::PROC_GS_BIND_FROM => {
                    // Validate inside `bind_from<Req, R>(req, from) -> From<R>`:
                    // After monomorphization, the enclosing `bind_from` instance has `fn_ret_ty = From<R>`
                    // (or `structs.get(ret_struct)`). Even better: inside `handle_call`, check if `bind_from`
                    // return type matches `active_call_reply`!
                    *expr = Expr::Boolean(true);
                }

                // ---- Polymorphic runtime intrinsics specialized per concrete type ----
                ps::PROC_SEND_OP => {
                    let msg_ty = tables
                        .infer_expr_type(&arguments[1], locals, None)
                        .unwrap_or_else(|| plain("i64"));
                    let spec = format!("{SEND_SPEC_PREFIX}{}", type_hash(&msg_ty));
                    register_sig(
                        &spec,
                        vec![
                            Parameter {
                                name: "target".into(),
                                ty: plain(ps::PROC_PID_TYPE),
                            },
                            Parameter {
                                name: "msg".into(),
                                ty: msg_ty,
                            },
                        ],
                        None,
                    );
                    **callee = Expr::Variable(spec);
                }
                ps::PROC_SEND_AFTER => {
                    // Coerce positive integer literal `ms` to `u64` if needed
                    coerce_u64_literal(&mut arguments[0]);
                    let msg_ty = tables
                        .infer_expr_type(&arguments[2], locals, None)
                        .unwrap_or_else(|| plain("i64"));
                    let spec = format!("{SEND_AFTER_SPEC_PREFIX}{}", type_hash(&msg_ty));
                    register_sig(
                        &spec,
                        vec![
                            Parameter {
                                name: "ms".into(),
                                ty: plain("u64"),
                            },
                            Parameter {
                                name: "target".into(),
                                ty: plain(ps::PROC_PID_TYPE),
                            },
                            Parameter {
                                name: "msg".into(),
                                ty: msg_ty,
                            },
                        ],
                        Some(plain(ps::PROC_TIMER_REF_TYPE)),
                    );
                    **callee = Expr::Variable(spec);
                }
                ps::PROC_RECV_TRY_PEEK => {
                    let Expr::String(uid) = &arguments[1] else {
                        return fail("internal receive try_peek missing arm uid");
                    };
                    let Some(msg_ty) = arm_types.get(uid).cloned() else {
                        if tables.retain_meta {
                            return Ok(());
                        }
                        return fail(format!(
                            "{E_AMBIGUOUS_RECV_TYPE}: cannot uniquely infer static message type for receive arm"
                        ));
                    };
                    let spec = format!("{RECV_TRY_PEEK_SPEC_PREFIX}{}", type_hash(&msg_ty));
                    register_sig(
                        &spec,
                        vec![Parameter {
                            name: "tag".into(),
                            ty: plain("u64"),
                        }],
                        Some(Type {
                            name: "Option".into(),
                            arguments: vec![msg_ty],
                        }),
                    );
                    arguments.truncate(1);
                    **callee = Expr::Variable(spec);
                }
                ps::PROC_RECV_TAKE => {
                    let Expr::String(uid) = &arguments[0] else {
                        return fail("internal receive take missing arm uid");
                    };
                    let Some(msg_ty) = arm_types.get(uid).cloned() else {
                        if tables.retain_meta {
                            return Ok(());
                        }
                        return fail(format!(
                            "{E_AMBIGUOUS_RECV_TYPE}: cannot uniquely infer static message type for receive arm"
                        ));
                    };
                    let spec = format!("{RECV_TAKE_SPEC_PREFIX}{}", type_hash(&msg_ty));
                    register_sig(&spec, Vec::new(), Some(msg_ty));
                    arguments.clear();
                    **callee = Expr::Variable(spec);
                }
                ps::PROC_RECV_WAIT_TAKE => {
                    let Expr::String(uid) = &arguments[0] else {
                        return fail("internal receive wait_take missing arm uid");
                    };
                    let Some(msg_ty) = arm_types.get(uid).cloned() else {
                        if tables.retain_meta {
                            return Ok(());
                        }
                        return fail(format!(
                            "{E_AMBIGUOUS_RECV_TYPE}: cannot uniquely infer static message type for receive arm"
                        ));
                    };
                    let spec = format!("{RECV_WAIT_TAKE_SPEC_PREFIX}{}", type_hash(&msg_ty));
                    register_sig(&spec, Vec::new(), Some(msg_ty));
                    arguments.clear();
                    **callee = Expr::Variable(spec);
                }
                ps::PROC_RECV_WAIT_TAKE_OPT => {
                    let Expr::String(uid) = &arguments[1] else {
                        return fail("internal receive wait_take_opt missing arm uid");
                    };
                    let Some(msg_ty) = arm_types.get(uid).cloned() else {
                        if tables.retain_meta {
                            return Ok(());
                        }
                        return fail(format!(
                            "{E_AMBIGUOUS_RECV_TYPE}: cannot uniquely infer static message type for receive arm"
                        ));
                    };
                    let spec = format!("{RECV_WAIT_TAKE_OPT_SPEC_PREFIX}{}", type_hash(&msg_ty));
                    register_sig(
                        &spec,
                        vec![Parameter {
                            name: "timeout_ms".into(),
                            ty: plain("u64"),
                        }],
                        Some(Type {
                            name: "Option".into(),
                            arguments: vec![msg_ty],
                        }),
                    );
                    arguments.truncate(1);
                    **callee = Expr::Variable(spec);
                }
                ps::PROC_GS_CALL => {
                    let req_ty = tables
                        .infer_expr_type(&arguments[1], locals, None)
                        .ok_or_else(|| {
                            CodegenError("cannot infer gen_server:call request type".into())
                        })?;
                    let reply_ty = tables.resolve_gs_call_reply(&arguments[1], locals)?;
                    let spec = format!("{GS_CALL_SPEC_PREFIX}{}", pair_hash(&req_ty, &reply_ty));
                    let out_ty = Type {
                        name: "Result".into(),
                        arguments: vec![reply_ty, tables.call_error_ty.clone()],
                    };
                    register_sig(
                        &spec,
                        vec![
                            Parameter {
                                name: "server".into(),
                                ty: plain(ps::PROC_PID_TYPE),
                            },
                            Parameter {
                                name: "req".into(),
                                ty: req_ty,
                            },
                            Parameter {
                                name: "timeout_ms".into(),
                                ty: plain("u64"),
                            },
                        ],
                        Some(out_ty),
                    );
                    **callee = Expr::Variable(spec);
                }
                ps::PROC_GS_CAST => {
                    let msg_ty = tables
                        .infer_expr_type(&arguments[1], locals, None)
                        .ok_or_else(|| {
                            CodegenError("cannot infer gen_server:cast message type".into())
                        })?;
                    let spec = format!("{GS_CAST_SPEC_PREFIX}{}", type_hash(&msg_ty));
                    register_sig(
                        &spec,
                        vec![
                            Parameter {
                                name: "server".into(),
                                ty: plain(ps::PROC_PID_TYPE),
                            },
                            Parameter {
                                name: "msg".into(),
                                ty: msg_ty,
                            },
                        ],
                        None,
                    );
                    **callee = Expr::Variable(spec);
                }
                ps::PROC_GS_STAGE_REPLY => {
                    let resp_ty = tables
                        .infer_expr_type(&arguments[0], locals, None)
                        .unwrap_or_else(|| plain("i64"));
                    if let Some((c_enum, c_var, exp_reply)) = active_call_reply {
                        if &resp_ty != exp_reply {
                            return fail(format!(
                                "gen_server handle_call branch `{c_enum}::{c_var}` declared reply type `{}`, but replied with `{}`",
                                type_key(exp_reply),
                                type_key(&resp_ty)
                            ));
                        }
                    }
                    let spec = format!("{GS_STAGE_REPLY_SPEC_PREFIX}{}", type_hash(&resp_ty));
                    register_sig(
                        &spec,
                        vec![Parameter {
                            name: "resp".into(),
                            ty: resp_ty,
                        }],
                        None,
                    );
                    **callee = Expr::Variable(spec);
                }
                ps::PROC_GS_REPLY_TO => {
                    let resp_ty = tables
                        .infer_expr_type(&arguments[2], locals, None)
                        .unwrap_or_else(|| plain("i64"));
                    let spec = format!("{GS_REPLY_TO_SPEC_PREFIX}{}", type_hash(&resp_ty));
                    register_sig(
                        &spec,
                        vec![
                            Parameter {
                                name: "caller".into(),
                                ty: plain(ps::PROC_PID_TYPE),
                            },
                            Parameter {
                                name: "reply_token".into(),
                                ty: plain("u64"),
                            },
                            Parameter {
                                name: "resp".into(),
                                ty: resp_ty,
                            },
                        ],
                        Some(plain("bool")),
                    );
                    **callee = Expr::Variable(spec);
                }
                ps::PROC_GS_TAKE_CALL => {
                    let out_ty = expected.cloned().ok_or_else(|| {
                        CodegenError("internal gs_take_call requires target tuple type".into())
                    })?;
                    let spec = format!("{GS_TAKE_CALL_SPEC_PREFIX}{}", type_hash(&out_ty));
                    register_sig(&spec, Vec::new(), Some(out_ty));
                    **callee = Expr::Variable(spec);
                }
                ps::PROC_GS_TAKE_CAST => {
                    let out_ty = expected.cloned().ok_or_else(|| {
                        CodegenError("internal gs_take_cast requires target Cast type".into())
                    })?;
                    let spec = format!("{GS_TAKE_CAST_SPEC_PREFIX}{}", type_hash(&out_ty));
                    register_sig(&spec, Vec::new(), Some(out_ty));
                    **callee = Expr::Variable(spec);
                }
                ps::PROC_GS_TAKE_INFO_TERM => {
                    let out_ty = expected.cloned().ok_or_else(|| {
                        CodegenError(
                            "internal gs_take_info_term requires InfoPayload type".into(),
                        )
                    })?;
                    let spec = format!("{GS_TAKE_INFO_TERM_SPEC_PREFIX}{}", type_hash(&out_ty));
                    register_sig(&spec, Vec::new(), Some(out_ty));
                    **callee = Expr::Variable(spec);
                }
                ps::PROC_GS_TAKE_INFO_TYPED => {
                    let out_ty = expected.cloned().ok_or_else(|| {
                        CodegenError("internal gs_take_info_typed requires Info type".into())
                    })?;
                    let spec = format!("{GS_TAKE_INFO_TYPED_SPEC_PREFIX}{}", type_hash(&out_ty));
                    register_sig(&spec, Vec::new(), Some(out_ty));
                    **callee = Expr::Variable(spec);
                }

                // ---- Fixed-signature runtime intrinsics ----
                ps::PROC_SELF => {
                    register_sig(ps::PROC_SELF, Vec::new(), Some(plain(ps::PROC_PID_TYPE)));
                }
                ps::PROC_RECV_REWIND => {
                    register_sig(
                        ps::PROC_RECV_REWIND,
                        vec![Parameter {
                            name: "mark_serial".into(),
                            ty: plain("u64"),
                        }],
                        None,
                    );
                }
                ps::PROC_RECV_WAIT => {
                    register_sig(
                        ps::PROC_RECV_WAIT,
                        vec![Parameter {
                            name: "timeout_ms".into(),
                            ty: plain("u64"),
                        }],
                        Some(plain("u64")),
                    );
                }
                ps::PROC_RECV_DROP => {
                    register_sig(ps::PROC_RECV_DROP, Vec::new(), None);
                }
                ps::PROC_RECV_SKIP => {
                    register_sig(ps::PROC_RECV_SKIP, Vec::new(), None);
                }
                ps::PROC_LINK => {
                    register_sig(
                        ps::PROC_LINK,
                        vec![Parameter {
                            name: "target".into(),
                            ty: plain(ps::PROC_PID_TYPE),
                        }],
                        Some(plain("bool")),
                    );
                }
                ps::PROC_UNLINK => {
                    register_sig(
                        ps::PROC_UNLINK,
                        vec![Parameter {
                            name: "target".into(),
                            ty: plain(ps::PROC_PID_TYPE),
                        }],
                        None,
                    );
                }
                ps::PROC_TRAP_EXIT => {
                    register_sig(
                        ps::PROC_TRAP_EXIT,
                        vec![Parameter {
                            name: "enable".into(),
                            ty: plain("bool"),
                        }],
                        Some(plain("bool")),
                    );
                }
                ps::PROC_EXIT_SIGNAL => {
                    register_sig(
                        ps::PROC_EXIT_SIGNAL,
                        vec![
                            Parameter {
                                name: "target".into(),
                                ty: plain(ps::PROC_PID_TYPE),
                            },
                            Parameter {
                                name: "reason".into(),
                                ty: plain(PROC_EXIT_REASON_TYPE),
                            },
                        ],
                        Some(plain("bool")),
                    );
                }
                ps::PROC_EXIT_SELF => {
                    register_sig(
                        ps::PROC_EXIT_SELF,
                        vec![Parameter {
                            name: "reason".into(),
                            ty: plain(PROC_EXIT_REASON_TYPE),
                        }],
                        None,
                    );
                }
                ps::PROC_MONITOR => {
                    register_sig(
                        ps::PROC_MONITOR,
                        vec![Parameter {
                            name: "target".into(),
                            ty: plain(ps::PROC_PID_TYPE),
                        }],
                        Some(plain(ps::PROC_MONITOR_REF_TYPE)),
                    );
                }
                ps::PROC_DEMONITOR => {
                    register_sig(
                        ps::PROC_DEMONITOR,
                        vec![
                            Parameter {
                                name: "mref".into(),
                                ty: plain(ps::PROC_MONITOR_REF_TYPE),
                            },
                            Parameter {
                                name: "flush".into(),
                                ty: plain("bool"),
                            },
                        ],
                        Some(plain("bool")),
                    );
                }
                ps::PROC_REGISTER => {
                    register_sig(
                        ps::PROC_REGISTER,
                        vec![
                            Parameter {
                                name: "name".into(),
                                ty: plain("atom"),
                            },
                            Parameter {
                                name: "pid".into(),
                                ty: plain(ps::PROC_PID_TYPE),
                            },
                        ],
                        Some(plain("bool")),
                    );
                }
                ps::PROC_UNREGISTER => {
                    register_sig(
                        ps::PROC_UNREGISTER,
                        vec![Parameter {
                            name: "name".into(),
                            ty: plain("atom"),
                        }],
                        Some(plain("bool")),
                    );
                }
                ps::PROC_WHEREIS => {
                    register_sig(
                        ps::PROC_WHEREIS,
                        vec![Parameter {
                            name: "name".into(),
                            ty: plain("atom"),
                        }],
                        Some(Type {
                            name: "Option".into(),
                            arguments: vec![plain(ps::PROC_PID_TYPE)],
                        }),
                    );
                }
                ps::PROC_IS_ALIVE => {
                    register_sig(
                        ps::PROC_IS_ALIVE,
                        vec![Parameter {
                            name: "pid".into(),
                            ty: plain(ps::PROC_PID_TYPE),
                        }],
                        Some(plain("bool")),
                    );
                }
                ps::PROC_HIBERNATE => {
                    register_sig(ps::PROC_HIBERNATE, Vec::new(), None);
                }
                ps::PROC_INFO => {
                    register_sig(
                        ps::PROC_INFO,
                        vec![Parameter {
                            name: "pid".into(),
                            ty: plain(ps::PROC_PID_TYPE),
                        }],
                        Some(Type {
                            name: "Option".into(),
                            arguments: vec![plain(PROC_INFO_TYPE)],
                        }),
                    );
                }
                ps::PROC_MAKE_REF => {
                    let rty = if tables.has_local_ref_struct { REF_TYPE } else { "Ref" };
                    register_sig(ps::PROC_MAKE_REF, Vec::new(), Some(plain(rty)));
                }
                ps::PROC_CANCEL_TIMER => {
                    register_sig(
                        ps::PROC_CANCEL_TIMER,
                        vec![Parameter {
                            name: "tref".into(),
                            ty: plain(ps::PROC_TIMER_REF_TYPE),
                        }],
                        Some(plain("bool")),
                    );
                }
                ps::PROC_READ_TIMER => {
                    register_sig(
                        ps::PROC_READ_TIMER,
                        vec![Parameter {
                            name: "tref".into(),
                            ty: plain(ps::PROC_TIMER_REF_TYPE),
                        }],
                        Some(Type {
                            name: "Option".into(),
                            arguments: vec![plain("u64")],
                        }),
                    );
                }
                ps::PROC_GS_INIT_ACK_OK => {
                    register_sig(ps::PROC_GS_INIT_ACK_OK, Vec::new(), None);
                }
                ps::PROC_GS_INIT_ACK_ERR => {
                    register_sig(
                        ps::PROC_GS_INIT_ACK_ERR,
                        vec![Parameter {
                            name: "reason".into(),
                            ty: plain(PROC_EXIT_REASON_TYPE),
                        }],
                        None,
                    );
                }
                ps::PROC_GS_WAIT_EVENT => {
                    register_sig(
                        ps::PROC_GS_WAIT_EVENT,
                        vec![Parameter {
                            name: "timeout_ms".into(),
                            ty: plain("u64"),
                        }],
                        Some(plain("u64")),
                    );
                }
                ps::PROC_GS_TAKE_EXIT => {
                    register_sig(
                        ps::PROC_GS_TAKE_EXIT,
                        Vec::new(),
                        Some(Type {
                            name: TUPLE_TYPE.into(),
                            arguments: vec![plain(ps::PROC_PID_TYPE), plain(PROC_EXIT_REASON_TYPE)],
                        }),
                    );
                }
                ps::PROC_GS_TAKE_DOWN => {
                    register_sig(
                        ps::PROC_GS_TAKE_DOWN,
                        Vec::new(),
                        Some(Type {
                            name: TUPLE_TYPE.into(),
                            arguments: vec![
                                plain(ps::PROC_MONITOR_REF_TYPE),
                                plain(ps::PROC_PID_TYPE),
                                plain(PROC_EXIT_REASON_TYPE),
                            ],
                        }),
                    );
                }
                ps::PROC_GS_DISCARD_FRONT => {
                    register_sig(ps::PROC_GS_DISCARD_FRONT, Vec::new(), None);
                }
                ps::PROC_GS_COMMIT_REPLY => {
                    arguments.clear();
                    register_sig(ps::PROC_GS_COMMIT_REPLY, Vec::new(), None);
                }
                ps::PROC_GS_IS_PARENT => {
                    register_sig(
                        ps::PROC_GS_IS_PARENT,
                        vec![Parameter {
                            name: "pid".into(),
                            ty: plain(ps::PROC_PID_TYPE),
                        }],
                        Some(plain("bool")),
                    );
                }
                other => {
                    if !tables.retain_meta {
                        try_specialize_proc_tcp_call(other, callee, arguments, register_sig);
                    }
                }
            }
            Ok(())
        }
        Expr::Unary { operand, .. } | Expr::Field { base: operand, .. } => specialize_expr(
            operand,
            locals,
            None,
            active_call_reply,
            is_handle_call,
            tables,
            sent_types,
            arm_types,
            register_sig,
        ),
        Expr::Binary { left, right, .. }
        | Expr::Index {
            base: left,
            index: right,
        } => {
            specialize_expr(
                left,
                locals,
                None,
                active_call_reply,
                is_handle_call,
                tables,
                sent_types,
                arm_types,
                register_sig,
            )?;
            specialize_expr(
                right,
                locals,
                None,
                active_call_reply,
                is_handle_call,
                tables,
                sent_types,
                arm_types,
                register_sig,
            )
        }
        Expr::Record { fields, .. } => {
            for (_, v) in fields {
                specialize_expr(
                    v,
                    locals,
                    None,
                    active_call_reply,
                    is_handle_call,
                    tables,
                    sent_types,
                    arm_types,
                    register_sig,
                )?;
            }
            Ok(())
        }
        Expr::Array(items) => {
            let elem_exp = expected.and_then(|e| e.arguments.first());
            for item in items {
                specialize_expr(
                    item,
                    locals,
                    elem_exp,
                    active_call_reply,
                    is_handle_call,
                    tables,
                    sent_types,
                    arm_types,
                    register_sig,
                )?;
            }
            Ok(())
        }
        Expr::Slice { base, start, end } => {
            specialize_expr(
                base,
                locals,
                None,
                active_call_reply,
                is_handle_call,
                tables,
                sent_types,
                arm_types,
                register_sig,
            )?;
            if let Some(s) = start {
                specialize_expr(
                    s,
                    locals,
                    None,
                    active_call_reply,
                    is_handle_call,
                    tables,
                    sent_types,
                    arm_types,
                    register_sig,
                )?;
            }
            if let Some(e) = end {
                specialize_expr(
                    e,
                    locals,
                    None,
                    active_call_reply,
                    is_handle_call,
                    tables,
                    sent_types,
                    arm_types,
                    register_sig,
                )?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

#[allow(clippy::too_many_arguments)]
fn specialize_stmts_with_arms(
    stmts: &mut [Statement],
    locals: &mut HashMap<String, Type>,
    fn_ret_ty: Option<&Type>,
    active_call_reply: Option<(&str, &str, &Type)>,
    is_handle_call: bool,
    tables: &TypeTables,
    sent_types: &[SentMsg],
    arm_types: &mut HashMap<String, Type>,
    register_sig: &mut impl FnMut(&str, Vec<Parameter>, Option<Type>) -> String,
) -> Result<()> {
    let len = stmts.len();
    for (idx, st) in stmts.iter_mut().enumerate() {
        let is_last = idx + 1 == len;
        let tail_exp = if is_last { fn_ret_ty } else { None };
        match st {
            Statement::Let { name, ty, value } => {
                specialize_expr(
                    value,
                    locals,
                    ty.as_ref(),
                    active_call_reply,
                    is_handle_call,
                    tables,
                    sent_types,
                    arm_types,
                    register_sig,
                )?;
                let resolved = ty
                    .clone()
                    .or_else(|| tables.infer_expr_type(value, locals, None));
                if let Some(t) = resolved {
                    locals.insert(name.clone(), t);
                }
            }
            Statement::Expr(e) => {
                specialize_expr(
                    e,
                    locals,
                    tail_exp,
                    active_call_reply,
                    is_handle_call,
                    tables,
                    sent_types,
                    arm_types,
                    register_sig,
                )?;
            }
            Statement::Return(Some(e)) => {
                specialize_expr(
                    e,
                    locals,
                    fn_ret_ty,
                    active_call_reply,
                    is_handle_call,
                    tables,
                    sent_types,
                    arm_types,
                    register_sig,
                )?;
            }
            Statement::Block(b) => {
                let mut inner = locals.clone();
                specialize_stmts_with_arms(
                    b,
                    &mut inner,
                    tail_exp,
                    active_call_reply,
                    is_handle_call,
                    tables,
                    sent_types,
                    arm_types,
                    register_sig,
                )?;
            }
            Statement::If {
                condition,
                then_body,
                else_body,
            } => {
                specialize_expr(
                    condition,
                    locals,
                    Some(&plain("bool")),
                    active_call_reply,
                    is_handle_call,
                    tables,
                    sent_types,
                    arm_types,
                    register_sig,
                )?;
                let mut t_loc = locals.clone();
                specialize_stmts_with_arms(
                    then_body,
                    &mut t_loc,
                    tail_exp,
                    active_call_reply,
                    is_handle_call,
                    tables,
                    sent_types,
                    arm_types,
                    register_sig,
                )?;
                let mut e_loc = locals.clone();
                specialize_stmts_with_arms(
                    else_body,
                    &mut e_loc,
                    tail_exp,
                    active_call_reply,
                    is_handle_call,
                    tables,
                    sent_types,
                    arm_types,
                    register_sig,
                )?;
            }
            Statement::While { condition, body } => {
                specialize_expr(
                    condition,
                    locals,
                    Some(&plain("bool")),
                    active_call_reply,
                    is_handle_call,
                    tables,
                    sent_types,
                    arm_types,
                    register_sig,
                )?;
                let mut b_loc = locals.clone();
                specialize_stmts_with_arms(
                    body,
                    &mut b_loc,
                    None,
                    active_call_reply,
                    is_handle_call,
                    tables,
                    sent_types,
                    arm_types,
                    register_sig,
                )?;
            }
            Statement::For {
                name,
                iterable,
                body,
            } => {
                specialize_expr(
                    iterable,
                    locals,
                    None,
                    active_call_reply,
                    is_handle_call,
                    tables,
                    sent_types,
                    arm_types,
                    register_sig,
                )?;
                let mut b_loc = locals.clone();
                if let Some(ity) = tables.infer_expr_type(iterable, locals, None) {
                    if let Some(elem) = ity.arguments.first() {
                        b_loc.insert(name.clone(), elem.clone());
                    }
                }
                specialize_stmts_with_arms(
                    body,
                    &mut b_loc,
                    None,
                    active_call_reply,
                    is_handle_call,
                    tables,
                    sent_types,
                    arm_types,
                    register_sig,
                )?;
            }
            Statement::Match { scrutinee, arms } => {
                try_pre_resolve_receive_match_stmt(
                    scrutinee,
                    arms,
                    locals,
                    tail_exp,
                    tables,
                    sent_types,
                    arm_types,
                )?;
                specialize_expr(
                    scrutinee,
                    locals,
                    None,
                    active_call_reply,
                    is_handle_call,
                    tables,
                    sent_types,
                    arm_types,
                    register_sig,
                )?;
                let sty = tables.infer_expr_type(scrutinee, locals, None);
                for arm in arms {
                    let mut arm_loc = locals.clone();
                    tables.bind_pattern_locals(&arm.pattern, sty.as_ref(), &mut arm_loc);
                    let branch_reply = if is_handle_call {
                        resolve_branch_call_reply(&arm.pattern, tables).or(active_call_reply)
                    } else {
                        active_call_reply
                    };
                    specialize_stmts_with_arms(
                        &mut arm.body,
                        &mut arm_loc,
                        tail_exp,
                        branch_reply,
                        is_handle_call,
                        tables,
                        sent_types,
                        arm_types,
                        register_sig,
                    )?;
                }
            }
            Statement::Return(None) | Statement::Break | Statement::Continue => {}
        }
    }
    Ok(())
}

fn coerce_u64_literal(expr: &mut Expr) {
    match expr {
        Expr::Integer(n) if *n >= 0 => *expr = Expr::UnsignedInteger(*n as u64),
        Expr::Group(inner) => coerce_u64_literal(inner),
        _ => {}
    }
}

fn lower_timeout_expr(
    mut t_arg: Expr,
    locals: &HashMap<String, Type>,
    tables: &TypeTables,
    register_sig: &mut impl FnMut(&str, Vec<Parameter>, Option<Type>) -> String,
) -> Result<Expr> {
    match bare(&t_arg) {
        Expr::Atom(a) => {
            if a == "infinity" {
                return Ok(Expr::UnsignedInteger(u64::MAX));
            }
            return fail(format!(
                "invalid timeout atom `'{a}'`; only `'infinity'` is valid"
            ));
        }
        Expr::UnsignedInteger(ms) => {
            return Ok(Expr::UnsignedInteger((*ms).min(u64::MAX - 1)));
        }
        Expr::Integer(ms) => {
            if *ms < 0 {
                return fail("timeout milliseconds cannot be negative");
            }
            return Ok(Expr::UnsignedInteger((*ms as u64).min(u64::MAX - 1)));
        }
        _ => {}
    }

    coerce_u64_literal(&mut t_arg);
    let ty = tables.infer_expr_type(&t_arg, locals, Some(&plain("u64")));
    match ty.as_ref().map(|t| t.name.as_str()) {
        Some("u64") => {
            let v = "__cel_proc_tms_u64";
            Ok(Expr::Case {
                scrutinee: Box::new(Expr::Boolean(true)),
                arms: vec![MatchArm {
                    pattern: Pattern::Wildcard,
                    body: vec![
                        Statement::Let {
                            name: v.into(),
                            ty: Some(plain("u64")),
                            value: t_arg,
                        },
                        Statement::Expr(Expr::Case {
                            scrutinee: Box::new(Expr::Binary {
                                operator: "==".into(),
                                left: Box::new(Expr::Variable(v.into())),
                                right: Box::new(Expr::UnsignedInteger(u64::MAX)),
                            }),
                            arms: vec![
                                MatchArm {
                                    pattern: Pattern::Bool(true),
                                    body: vec![Statement::Expr(Expr::UnsignedInteger(
                                        u64::MAX - 1,
                                    ))],
                                },
                                MatchArm {
                                    pattern: Pattern::Bool(false),
                                    body: vec![Statement::Expr(Expr::Variable(v.into()))],
                                },
                            ],
                        }),
                    ],
                }],
            })
        }
        Some("i64") => {
            let helper = "__cel_proc_timeout_i64";
            register_sig(
                helper,
                vec![Parameter {
                    name: "ms".into(),
                    ty: plain("i64"),
                }],
                Some(plain("u64")),
            );
            Ok(mk_call(helper, vec![t_arg]))
        }
        Some("atom") => {
            let helper = "__cel_proc_timeout_atom";
            register_sig(
                helper,
                vec![Parameter {
                    name: "a".into(),
                    ty: plain("atom"),
                }],
                Some(plain("u64")),
            );
            Ok(mk_call(helper, vec![t_arg]))
        }
        Some(PROC_TIMEOUT_TYPE) => {
            let v = "__cel_proc_tms_enum";
            Ok(Expr::Case {
                scrutinee: Box::new(t_arg),
                arms: vec![
                    MatchArm {
                        pattern: Pattern::Variant {
                            name: format!("{PROC_TIMEOUT_TYPE}::Infinity"),
                            binding: None,
                        },
                        body: vec![Statement::Expr(Expr::UnsignedInteger(u64::MAX))],
                    },
                    MatchArm {
                        pattern: Pattern::Variant {
                            name: format!("{PROC_TIMEOUT_TYPE}::Ms"),
                            binding: Some(v.into()),
                        },
                        body: vec![Statement::Expr(Expr::Case {
                            scrutinee: Box::new(Expr::Binary {
                                operator: "==".into(),
                                left: Box::new(Expr::Variable(v.into())),
                                right: Box::new(Expr::UnsignedInteger(u64::MAX)),
                            }),
                            arms: vec![
                                MatchArm {
                                    pattern: Pattern::Bool(true),
                                    body: vec![Statement::Expr(Expr::UnsignedInteger(
                                        u64::MAX - 1,
                                    ))],
                                },
                                MatchArm {
                                    pattern: Pattern::Bool(false),
                                    body: vec![Statement::Expr(Expr::Variable(v.into()))],
                                },
                            ],
                        })],
                    },
                ],
            })
        }
        Some(other) if other == "CallOptions" || other.ends_with("_11_CallOptions") => {
            Ok(Expr::Field {
                base: Box::new(t_arg),
                name: "timeout_ms".into(),
            })
        }
        _ => fail("timeout must be `'infinity'`, non-negative integer milliseconds, `Timeout`, or `CallOptions`"),
    }
}

// ---------------------------------------------------------------------------
// Self-Tail-Call Elimination (Erlang TCO -> `Statement::While`)
// ---------------------------------------------------------------------------

fn collect_pattern_bindings_tco(pat: &Pattern, out: &mut HashSet<String>) {
    if let Pattern::Variant { binding: Some(b), .. } = pat {
        if b != "_" {
            out.insert(b.clone());
        }
    }
}

fn expr_has_comprehension_or_fn_ref_to(expr: &Expr, param_names: &HashSet<String>) -> bool {
    if matches!(expr, Expr::Comprehension { .. }) {
        return true;
    }
    if let Expr::Call { callee, arguments } = expr {
        if matches!(bare(callee), Expr::Variable(n) if n == "fn_ref")
            && arguments
                .first()
                .is_some_and(|a| matches!(bare(a), Expr::Variable(v) if param_names.contains(v)))
        {
            return true;
        }
    }
    let mut bad = false;
    celc_parser::ast_walk::visit_children(expr, &mut |child| {
        if !bad && expr_has_comprehension_or_fn_ref_to(child, param_names) {
            bad = true;
        }
    });
    bad
}

fn stmts_have_comprehension_or_fn_ref_to(stmts: &[Statement], param_names: &HashSet<String>) -> bool {
    let mut bad = false;
    celc_parser::ast_walk::visit_block(stmts, &mut |e| {
        if !bad && expr_has_comprehension_or_fn_ref_to(e, param_names) {
            bad = true;
        }
    });
    bad
}

fn match_self_call<'a>(expr: &'a Expr, fn_name: &str, arity: usize) -> Option<&'a [Expr]> {
    let mut cur = bare(expr);
    if let Expr::Unary { operator, operand } = cur {
        if operator == "await" {
            cur = bare(operand);
        }
    }
    if let Expr::Call { callee, arguments } = cur {
        if matches!(bare(callee), Expr::Variable(n) if n == fn_name) && arguments.len() == arity {
            return Some(arguments.as_slice());
        }
    }
    None
}

fn take_self_call(expr: Expr, fn_name: &str, arity: usize) -> std::result::Result<Vec<Expr>, Expr> {
    match expr {
        Expr::Group(inner) => take_self_call(*inner, fn_name, arity).map_err(|e| Expr::Group(Box::new(e))),
        Expr::Unary { operator, operand } if operator == "await" => {
            match take_self_call(*operand, fn_name, arity) {
                Ok(args) => Ok(args),
                Err(restored) => Err(Expr::Unary {
                    operator,
                    operand: Box::new(restored),
                }),
            }
        }
        Expr::Call { callee, arguments }
            if matches!(bare(&callee), Expr::Variable(n) if n == fn_name)
                && arguments.len() == arity =>
        {
            Ok(arguments)
        }
        other => Err(other),
    }
}

fn expr_has_self_tail_call(expr: &Expr, fn_name: &str, arity: usize) -> bool {
    if match_self_call(expr, fn_name, arity).is_some() {
        return true;
    }
    match bare(expr) {
        Expr::Typed { expression, .. } => expr_has_self_tail_call(expression, fn_name, arity),
        Expr::Case { arms, .. } => arms
            .iter()
            .any(|a| stmts_have_self_tail_call(&a.body, fn_name, arity)),
        _ => false,
    }
}

fn stmts_have_self_tail_call(stmts: &[Statement], fn_name: &str, arity: usize) -> bool {
    let Some(last) = stmts.last() else {
        return false;
    };
    match last {
        Statement::Return(Some(e)) | Statement::Expr(e) => expr_has_self_tail_call(e, fn_name, arity),
        Statement::Block(inner) => stmts_have_self_tail_call(inner, fn_name, arity),
        Statement::If {
            then_body,
            else_body,
            ..
        } => {
            stmts_have_self_tail_call(then_body, fn_name, arity)
                || stmts_have_self_tail_call(else_body, fn_name, arity)
        }
        Statement::Match { arms, .. } => arms
            .iter()
            .any(|a| stmts_have_self_tail_call(&a.body, fn_name, arity)),
        _ => false,
    }
}

fn default_expr_for_tco_type(
    ty: &Type,
    types: &HashMap<String, TypeDecl>,
    depth: usize,
) -> Option<Expr> {
    if depth > 8 {
        return None;
    }
    match ty.name.as_str() {
        "bool" => Some(Expr::Boolean(false)),
        "u8" | "u16" | "u32" | "u64" => Some(Expr::UnsignedInteger(0)),
        "i8" | "i16" | "i32" | "i64" => Some(Expr::Integer(0)),
        "f32" | "f64" => Some(Expr::Float("0.0".into())),
        "char" => Some(Expr::Char('\0')),
        "atom" => Some(Expr::Atom("ok".into())),
        "String" => Some(Expr::String(String::new())),
        "Binary" => Some(Expr::BinaryLiteral(Vec::new())),
        "Vec" if ty.arguments.len() == 1 => Some(mk_call("vec_new", Vec::new())),
        "Map" if ty.arguments.len() == 2 => Some(mk_call("map_new", Vec::new())),
        "Option" if ty.arguments.len() == 1 => Some(Expr::Variable("None".into())),
        "Result" if ty.arguments.len() == 2 => {
            let ok_def = default_expr_for_tco_type(&ty.arguments[0], types, depth + 1)?;
            Some(mk_call("Ok", vec![ok_def]))
        }
        TUPLE_TYPE => {
            let mut fields = Vec::with_capacity(ty.arguments.len());
            let arity = ty.arguments.len();
            for (idx, arg_ty) in ty.arguments.iter().enumerate() {
                let fexpr = default_expr_for_tco_type(arg_ty, types, depth + 1)?;
                fields.push((tuple_field(arity, idx), fexpr));
            }
            Some(Expr::Record {
                name: TUPLE_TYPE.into(),
                fields,
            })
        }
        other if ty.arguments.is_empty() => match types.get(other)? {
            TypeDecl::Struct(s) if s.type_params.is_empty() => {
                let mut fields = Vec::with_capacity(s.fields.len());
                for f in &s.fields {
                    let fexpr = default_expr_for_tco_type(&f.ty, types, depth + 1)?;
                    fields.push((f.name.clone(), fexpr));
                }
                Some(Expr::Record {
                    name: s.name.clone(),
                    fields,
                })
            }
            TypeDecl::Enum(e) if e.type_params.is_empty() && !e.variants.is_empty() => {
                if let Some(unit_v) = e.variants.iter().find(|v| v.payload.is_none()) {
                    return Some(Expr::Variable(format!("{}::{}", e.name, unit_v.name)));
                }
                let first = &e.variants[0];
                let p_ty = first.payload.as_ref()?;
                let p_def = default_expr_for_tco_type(p_ty, types, depth + 1)?;
                Some(mk_call(&format!("{}::{}", e.name, first.name), vec![p_def]))
            }
            _ => None,
        },
        _ => None,
    }
}

fn rename_tco_expr(expr: &mut Expr, renames: &HashMap<String, String>) {
    if renames.is_empty() {
        return;
    }
    match expr {
        Expr::Variable(v) => {
            if let Some(nv) = renames.get(v.as_str()) {
                *v = nv.clone();
            }
        }
        Expr::Try(t) => {
            let mut b1 = renames.clone();
            rename_tco_stmts(&mut t.body, &mut b1);
            if let Some((s, e)) = &mut t.of_matcher {
                let mut sub = renames.clone();
                sub.remove(s);
                rename_tco_expr(e, &sub);
            }
            if let Some((s, _, e)) = &mut t.catch_matcher {
                let mut sub = renames.clone();
                sub.remove(s);
                rename_tco_expr(e, &sub);
            }
            let mut b2 = renames.clone();
            rename_tco_stmts(&mut t.after_body, &mut b2);
        }
        Expr::Case { scrutinee, arms } => {
            rename_tco_expr(scrutinee, renames);
            for arm in arms {
                let mut bound = HashSet::new();
                collect_pattern_bindings_tco(&arm.pattern, &mut bound);
                if bound.is_empty() {
                    let mut child = renames.clone();
                    rename_tco_stmts(&mut arm.body, &mut child);
                } else {
                    let mut child = renames.clone();
                    for b in bound {
                        child.remove(&b);
                    }
                    rename_tco_stmts(&mut arm.body, &mut child);
                }
            }
        }
        Expr::Call { callee, arguments } => {
            // Only rename `callee` if it's not a direct non-param function call, or if it IS in `renames`.
            rename_tco_expr(callee, renames);
            for a in arguments {
                rename_tco_expr(a, renames);
            }
        }
        _ => {
            celc_parser::ast_walk::children(expr, &mut |child| {
                rename_tco_expr(child, renames);
            });
        }
    }
}

fn rename_tco_stmts(stmts: &mut [Statement], renames: &mut HashMap<String, String>) {
    if renames.is_empty() {
        return;
    }
    for st in stmts {
        match st {
            Statement::Let { name, value, .. } => {
                rename_tco_expr(value, renames);
                renames.remove(name.as_str());
            }
            Statement::Expr(e) | Statement::Return(Some(e)) => {
                rename_tco_expr(e, renames);
            }
            Statement::Block(inner) => {
                let mut child = renames.clone();
                rename_tco_stmts(inner, &mut child);
            }
            Statement::If {
                condition,
                then_body,
                else_body,
            } => {
                rename_tco_expr(condition, renames);
                let mut t_ren = renames.clone();
                rename_tco_stmts(then_body, &mut t_ren);
                let mut e_ren = renames.clone();
                rename_tco_stmts(else_body, &mut e_ren);
            }
            Statement::While { condition, body } => {
                rename_tco_expr(condition, renames);
                let mut w_ren = renames.clone();
                rename_tco_stmts(body, &mut w_ren);
            }
            Statement::For {
                name,
                iterable,
                body,
            } => {
                rename_tco_expr(iterable, renames);
                let mut f_ren = renames.clone();
                f_ren.remove(name.as_str());
                rename_tco_stmts(body, &mut f_ren);
            }
            Statement::Match { scrutinee, arms } => {
                rename_tco_expr(scrutinee, renames);
                for arm in arms {
                    let mut bound = HashSet::new();
                    collect_pattern_bindings_tco(&arm.pattern, &mut bound);
                    let mut a_ren = renames.clone();
                    for b in bound {
                        a_ren.remove(&b);
                    }
                    rename_tco_stmts(&mut arm.body, &mut a_ren);
                }
            }
            Statement::Return(None) | Statement::Break | Statement::Continue => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn rewrite_tco_tail_expr(
    expr: Expr,
    has_output: bool,
    fn_name: &str,
    params: &[Parameter],
    carriers: &[String],
    seq: &mut usize,
    out: &mut Vec<Statement>,
) {
    if let Expr::Group(inner) = expr {
        rewrite_tco_tail_expr(*inner, has_output, fn_name, params, carriers, seq, out);
        return;
    }
    if let Expr::Typed { ty, expression } = expr {
        if expr_has_self_tail_call(&expression, fn_name, params.len()) {
            rewrite_tco_tail_expr(*expression, has_output, fn_name, params, carriers, seq, out);
        } else if has_output {
            out.push(Statement::Return(Some(Expr::Typed { ty, expression })));
        } else {
            out.push(Statement::Expr(Expr::Typed { ty, expression }));
            out.push(Statement::Return(None));
        }
        return;
    }
    match take_self_call(expr, fn_name, params.len()) {
        Ok(args) => {
            let call_id = *seq;
            *seq += 1;
            let mut updates: Vec<(usize, String)> = Vec::new();
            for (i, arg) in args.into_iter().enumerate() {
                if matches!(bare(&arg), Expr::Variable(v) if v == &carriers[i]) {
                    continue;
                }
                let tmp = format!("__cel_tco_a_{call_id}_{i}");
                out.push(Statement::Let {
                    name: tmp.clone(),
                    ty: Some(params[i].ty.clone()),
                    value: arg,
                });
                updates.push((i, tmp));
            }
            for (i, tmp) in updates {
                out.push(Statement::Expr(Expr::Binary {
                    operator: "=".into(),
                    left: Box::new(Expr::Variable(carriers[i].clone())),
                    right: Box::new(Expr::Variable(tmp)),
                }));
            }
            out.push(Statement::Continue);
        }
        Err(Expr::Case { scrutinee, mut arms })
            if arms
                .iter()
                .any(|a| stmts_have_self_tail_call(&a.body, fn_name, params.len())) =>
        {
            for arm in &mut arms {
                rewrite_tco_tail_block(&mut arm.body, has_output, fn_name, params, carriers, seq);
            }
            out.push(Statement::Match {
                scrutinee: *scrutinee,
                arms,
            });
        }
        Err(other) => {
            if has_output {
                out.push(Statement::Return(Some(other)));
            } else {
                out.push(Statement::Expr(other));
                out.push(Statement::Return(None));
            }
        }
    }
}

fn rewrite_tco_tail_block(
    stmts: &mut Vec<Statement>,
    has_output: bool,
    fn_name: &str,
    params: &[Parameter],
    carriers: &[String],
    seq: &mut usize,
) {
    let Some(last) = stmts.pop() else {
        if !has_output {
            stmts.push(Statement::Return(None));
        }
        return;
    };
    match last {
        Statement::Return(None) => {
            stmts.push(Statement::Return(None));
        }
        Statement::Return(Some(e)) => {
            rewrite_tco_tail_expr(e, true, fn_name, params, carriers, seq, stmts);
        }
        Statement::Expr(e) => {
            rewrite_tco_tail_expr(e, has_output, fn_name, params, carriers, seq, stmts);
        }
        Statement::Block(mut inner) => {
            rewrite_tco_tail_block(&mut inner, has_output, fn_name, params, carriers, seq);
            stmts.push(Statement::Block(inner));
        }
        Statement::If {
            condition,
            mut then_body,
            mut else_body,
        } => {
            rewrite_tco_tail_block(&mut then_body, has_output, fn_name, params, carriers, seq);
            rewrite_tco_tail_block(&mut else_body, has_output, fn_name, params, carriers, seq);
            stmts.push(Statement::If {
                condition,
                then_body,
                else_body,
            });
        }
        Statement::Match {
            scrutinee,
            mut arms,
        } => {
            for arm in &mut arms {
                rewrite_tco_tail_block(&mut arm.body, has_output, fn_name, params, carriers, seq);
            }
            stmts.push(Statement::Match { scrutinee, arms });
        }
        other => {
            stmts.push(other);
            if !has_output {
                stmts.push(Statement::Return(None));
            }
        }
    }
}

fn eliminate_self_tail_recursion(program: &mut Program) {
    let type_map: HashMap<String, TypeDecl> = program
        .types
        .iter()
        .map(|td| {
            let name = match td {
                TypeDecl::Struct(s) => s.name.clone(),
                TypeDecl::Enum(e) => e.name.clone(),
            };
            (name, td.clone())
        })
        .collect();

    for item in &mut program.items {
        let Item::Function(f) = item else {
            continue;
        };
        if !f.type_params.is_empty()
            || f.body.is_empty()
            || ps::is_proc_intrinsic(&f.name)
            || f.name == RUN_SPAWNED_ENTRY
            || f.params.iter().any(|p| p.name == f.name)
        {
            continue;
        }
        if !stmts_have_self_tail_call(&f.body, &f.name, f.params.len()) {
            continue;
        }
        let param_names: HashSet<String> = f.params.iter().map(|p| p.name.clone()).collect();
        if stmts_have_comprehension_or_fn_ref_to(&f.body, &param_names) {
            continue;
        }
        let fallback_ret = match &f.output {
            None => None,
            Some(ret_ty) => {
                let Some(def_expr) = default_expr_for_tco_type(ret_ty, &type_map, 0) else {
                    continue;
                };
                Some(def_expr)
            }
        };

        let carriers: Vec<String> = (0..f.params.len())
            .map(|i| format!("__cel_tco_p{i}"))
            .collect();
        let mut renames: HashMap<String, String> = f
            .params
            .iter()
            .enumerate()
            .map(|(i, p)| (p.name.clone(), carriers[i].clone()))
            .collect();

        let mut loop_body = std::mem::take(&mut f.body);
        rename_tco_stmts(&mut loop_body, &mut renames);

        let mut seq = 0usize;
        let has_output = f.output.is_some();
        rewrite_tco_tail_block(
            &mut loop_body,
            has_output,
            &f.name,
            &f.params,
            &carriers,
            &mut seq,
        );

        let mut new_body = Vec::with_capacity(f.params.len() + 3);
        for (i, p) in f.params.iter().enumerate() {
            new_body.push(Statement::Let {
                name: carriers[i].clone(),
                ty: Some(p.ty.clone()),
                value: Expr::Variable(p.name.clone()),
            });
        }
        new_body.push(Statement::While {
            condition: Expr::Boolean(true),
            body: loop_body,
        });
        if let Some(def_expr) = fallback_ret {
            new_body.push(Statement::Return(Some(def_expr)));
        }
        f.body = new_body;
    }
}

fn infer_proc_tcp_return_type(name: &str) -> Option<Type> {
    let res_ty = |ok: Type| Type {
        name: "Result".into(),
        arguments: vec![ok, plain("String")],
    };
    let opt_bin = || Type {
        name: "Option".into(),
        arguments: vec![plain("Binary")],
    };
    let base = celc_parser::runtime_primitives::timeout_base(name).unwrap_or(name);
    match base {
        ps::PROC_TCP_LISTEN
        | ps::PROC_TCP_CONNECT
        | ps::PROC_TCP_ACCEPT
        | ps::PROC_TCP_WRITE
        | ps::PROC_TCP_WRITE_PACKET
        | ps::PROC_TCP_WRITE_VECTORED
        | ps::PROC_TLS_LISTEN
        | ps::PROC_TLS_CONNECT
        | ps::PROC_H3_LISTEN
        | ps::PROC_H3_CONNECT
        | ps::PROC_H3_ACCEPT
        | ps::PROC_H3_ACCEPT_REQUEST
        | "std::http3::listen"
        | "std::http3::connect"
        | "std::http3::accept"
        | "std::http3::accept_request"
        | "std::net::tcp_listen"
        | "std::net::tls_listen"
        | "std::net::tcp_connect"
        | "std::net::tls_connect"
        | "std::net::tls_connect_with_ca"
        | "std::net::tcp_accept"
        | "std::net::tcp_accept_or_shutdown"
        | "std::net::tcp_write"
        | "std::net::tcp_write_vectored"
        | ps::PROC_UDP_OPEN
        | ps::PROC_UDP_SEND
        | ps::PROC_FS_WATCH_OPEN
        | ps::PROC_FS_WATCH_WATCHED_COUNT
        | "std::udp::open"
        | "std::udp::send"
        | "std::fs_watch::open"
        | "std::fs_watch::watched_count"
        | "std::net::tcp_write_frame"
        | "std::net::tcp_write_frame2"
        | "std::net::tcp_write_line" => Some(res_ty(plain("u64"))),
        ps::PROC_TCP_READ
        | ps::PROC_TCP_READ_EXACT
        | ps::PROC_TLS_UPGRADE_CLIENT
        | ps::PROC_TLS_HANDSHAKE
        | ps::PROC_DNS_RESOLVE
        | "std::net::tcp_read"
        | "std::net::tcp_read_or_shutdown"
        | "std::net::tcp_read_exact"
        | "std::net::tcp_read_exact_or_shutdown"
        | "std::net::tcp_exchange" => Some(res_ty(plain("Binary"))),
        "std::net::resolve" | "__cel_dns_resolve_vec" => Some(res_ty(Type {
            name: "Vec".into(),
            arguments: vec![plain("String")],
        })),
        ps::PROC_H3_READ_REQUEST
        | ps::PROC_H3_REQUEST
        | ps::PROC_FS_WATCH_RECV
        | "std::http3::read_request"
        | "std::http3::request"
        | "std::fs_watch::recv" => Some(res_ty(Type {
            name: "Vec".into(),
            arguments: vec![plain("Binary")],
        })),
        ps::PROC_TCP_READ_PACKET
        | "std::net::tcp_read_frame"
        | "std::net::tcp_read_frame_or_shutdown"
        | "std::net::tcp_read_frame2"
        | "std::net::tcp_read_frame2_or_shutdown"
        | "std::net::tcp_read_line"
        | "std::net::tcp_read_line_or_shutdown"
        | "std::net::tcp_read_until"
        | "std::net::tcp_read_until_or_shutdown" => Some(res_ty(opt_bin())),
        ps::PROC_TCP_CLOSE
        | ps::PROC_TCP_LINGER_CLOSE
        | ps::PROC_TCP_NODELAY
        | ps::PROC_TCP_SET_NODELAY
        | ps::PROC_TCP_SET_ACTIVE
        | ps::PROC_TCP_CONTROLLING_PROCESS
        | ps::PROC_H3_CONTROLLING_PROCESS
        | ps::PROC_H3_RESPOND
        | ps::PROC_H3_CLOSE
        | "std::http3::respond"
        | "std::http3::close"
        | "std::net::tcp_close"
        | ps::PROC_UDP_CLOSE
        | ps::PROC_FS_WATCH_SET_FILTER
        | ps::PROC_FS_WATCH_WATCH
        | ps::PROC_FS_WATCH_UNWATCH
        | ps::PROC_FS_WATCH_INJECT_OVERFLOW
        | ps::PROC_FS_WATCH_CLOSE
        | "std::udp::close"
        | "std::fs_watch::set_filter"
        | "std::fs_watch::watch"
        | "std::fs_watch::unwatch"
        | "std::fs_watch::inject_overflow"
        | "std::fs_watch::close"
        | "std::net::tcp_nodelay"
        | "std::net::tcp_set_nodelay"
        | "std::net::tcp_set_active" => Some(res_ty(plain("bool"))),
        ps::PROC_TCP_LOCAL_ADDR
        | ps::PROC_TCP_PEER_ADDR
        | ps::PROC_TLS_ALPN_PROTOCOL
        | ps::PROC_H3_LOCAL_ADDR
        | ps::PROC_H3_PEER_ADDR
        | ps::PROC_FS_WATCH_BACKEND
        | ps::PROC_FS_WATCH_PLATFORM_INFO
        | "std::fs_watch::backend"
        | "std::fs_watch::platform_info"
        | "std::http3::local_addr"
        | "std::net::tcp_local_addr"
        | "std::net::tcp_peer_addr" => Some(res_ty(plain("String"))),
        ps::PROC_UDP_LOCAL_ADDR | "std::udp::local_addr" => Some(res_ty(Type {
            name: TUPLE_TYPE.into(),
            arguments: vec![plain("String"), plain("u64")],
        })),
        ps::PROC_UDP_RECV | "std::udp::recv" => Some(res_ty(Type {
            name: TUPLE_TYPE.into(),
            arguments: vec![plain("String"), plain("u64"), plain("Binary")],
        })),
        _ => None,
    }
}

fn try_specialize_proc_tcp_call(
    callee_name: &str,
    callee: &mut Box<Expr>,
    arguments: &mut Vec<Expr>,
    register_sig: &mut impl FnMut(&str, Vec<Parameter>, Option<Type>) -> String,
) {
    let res_ty = |ok: Type| {
        Some(Type {
            name: "Result".into(),
            arguments: vec![ok, plain("String")],
        })
    };
    let opt_bin = || Type {
        name: "Option".into(),
        arguments: vec![plain("Binary")],
    };
    let param = |n: &str, t: &str| Parameter {
        name: n.into(),
        ty: plain(t),
    };

    if callee_name == ps::PROC_TCP_CONTROLLING_PROCESS && arguments.len() == 2 {
        register_sig(
            ps::PROC_TCP_CONTROLLING_PROCESS,
            vec![param("socket", "u64"), param("new_owner", ps::PROC_PID_TYPE)],
            res_ty(plain("bool")),
        );
        return;
    }
    if callee_name == ps::PROC_TCP_LINGER_CLOSE && arguments.len() == 1 {
        register_sig(
            ps::PROC_TCP_LINGER_CLOSE,
            vec![param("socket", "u64")],
            res_ty(plain("bool")),
        );
        return;
    }
    if callee_name == ps::PROC_TLS_LISTEN && arguments.len() == 4 {
        register_sig(
            ps::PROC_TLS_LISTEN,
            vec![
                param("addr", "String"),
                param("cert", "String"),
                param("key", "String"),
                param("alpn", "String"),
            ],
            res_ty(plain("u64")),
        );
        return;
    }
    if callee_name == ps::PROC_TLS_CONNECT && arguments.len() == 6 {
        register_sig(
            ps::PROC_TLS_CONNECT,
            vec![
                param("addr", "String"),
                param("server_name", "String"),
                param("ca", "String"),
                param("verify_none", "bool"),
                param("alpn", "String"),
                param("timeout_ms", "u64"),
            ],
            res_ty(plain("u64")),
        );
        return;
    }
    if callee_name == ps::PROC_TLS_UPGRADE_CLIENT && arguments.len() == 6 {
        register_sig(
            ps::PROC_TLS_UPGRADE_CLIENT,
            vec![
                param("socket", "u64"),
                param("server_name", "String"),
                param("ca", "String"),
                param("verify_none", "bool"),
                param("alpn", "String"),
                param("timeout_ms", "u64"),
            ],
            res_ty(plain("Binary")),
        );
        return;
    }
    if callee_name == ps::PROC_TLS_HANDSHAKE && arguments.len() == 2 {
        register_sig(
            ps::PROC_TLS_HANDSHAKE,
            vec![param("socket", "u64"), param("timeout_ms", "u64")],
            res_ty(plain("Binary")),
        );
        return;
    }
    if callee_name == ps::PROC_TLS_ALPN_PROTOCOL && arguments.len() == 1 {
        register_sig(
            ps::PROC_TLS_ALPN_PROTOCOL,
            vec![param("socket", "u64")],
            res_ty(plain("String")),
        );
        return;
    }
    if callee_name == ps::PROC_H3_PEER_ADDR && arguments.len() == 1 {
        register_sig(
            ps::PROC_H3_PEER_ADDR,
            vec![param("handle", "u64")],
            res_ty(plain("String")),
        );
        return;
    }
    if callee_name == ps::PROC_H3_CONTROLLING_PROCESS && arguments.len() == 2 {
        register_sig(
            ps::PROC_H3_CONTROLLING_PROCESS,
            vec![param("handle", "u64"), param("new_owner", ps::PROC_PID_TYPE)],
            res_ty(plain("bool")),
        );
        return;
    }
    if callee_name == ps::PROC_H3_CONNECT && arguments.len() == 5 {
        register_sig(
            ps::PROC_H3_CONNECT,
            vec![
                param("addr", "String"),
                param("server_name", "String"),
                param("ca", "String"),
                param("verify_none", "bool"),
                param("timeout_ms", "u64"),
            ],
            res_ty(plain("u64")),
        );
        return;
    }
    if callee_name == ps::PROC_UDP_OPEN && arguments.len() == 2 {
        register_sig(
            ps::PROC_UDP_OPEN,
            vec![param("port", "u64"), param("ip", "String")],
            res_ty(plain("u64")),
        );
        return;
    }
    if callee_name == ps::PROC_UDP_LOCAL_ADDR && arguments.len() == 1 {
        register_sig(
            ps::PROC_UDP_LOCAL_ADDR,
            vec![param("socket", "u64")],
            res_ty(Type {
                name: TUPLE_TYPE.into(),
                arguments: vec![plain("String"), plain("u64")],
            }),
        );
        return;
    }
    if callee_name == ps::PROC_UDP_SEND && arguments.len() == 5 {
        register_sig(
            ps::PROC_UDP_SEND,
            vec![
                param("socket", "u64"),
                param("ip", "String"),
                param("port", "u64"),
                param("data", "Binary"),
                param("timeout_ms", "u64"),
            ],
            res_ty(plain("u64")),
        );
        return;
    }
    if callee_name == ps::PROC_UDP_RECV && arguments.len() == 3 {
        register_sig(
            ps::PROC_UDP_RECV,
            vec![
                param("socket", "u64"),
                param("limit", "u64"),
                param("timeout_ms", "u64"),
            ],
            res_ty(Type {
                name: TUPLE_TYPE.into(),
                arguments: vec![plain("String"), plain("u64"), plain("Binary")],
            }),
        );
        return;
    }
    if callee_name == ps::PROC_UDP_CLOSE && arguments.len() == 1 {
        register_sig(
            ps::PROC_UDP_CLOSE,
            vec![param("socket", "u64")],
            res_ty(plain("bool")),
        );
        return;
    }
    let vec_str_ty = || Type {
        name: "Vec".into(),
        arguments: vec![plain("String")],
    };
    let vec_bin_ty = || Type {
        name: "Vec".into(),
        arguments: vec![plain("Binary")],
    };
    if callee_name == ps::PROC_FS_WATCH_OPEN && arguments.len() == 3 {
        register_sig(
            ps::PROC_FS_WATCH_OPEN,
            vec![param("mode", "String"), param("debounce_ms", "u64"), param("poll_interval_ms", "u64")],
            res_ty(plain("u64")),
        );
        return;
    }
    if callee_name == ps::PROC_FS_WATCH_SET_FILTER && arguments.len() == 3 {
        register_sig(
            ps::PROC_FS_WATCH_SET_FILTER,
            vec![param("handle", "u64"), Parameter { name: "flags".into(), ty: plain("u64") }, Parameter { name: "rules".into(), ty: vec_str_ty() }],
            res_ty(plain("bool")),
        );
        return;
    }
    if callee_name == ps::PROC_FS_WATCH_WATCH && arguments.len() == 3 {
        register_sig(
            ps::PROC_FS_WATCH_WATCH,
            vec![param("handle", "u64"), param("path", "String"), param("recursive", "bool")],
            res_ty(plain("bool")),
        );
        return;
    }
    if callee_name == ps::PROC_FS_WATCH_UNWATCH && arguments.len() == 2 {
        register_sig(
            ps::PROC_FS_WATCH_UNWATCH,
            vec![param("handle", "u64"), param("path", "String")],
            res_ty(plain("bool")),
        );
        return;
    }
    if callee_name == ps::PROC_FS_WATCH_RECV && arguments.len() == 2 {
        register_sig(
            ps::PROC_FS_WATCH_RECV,
            vec![param("handle", "u64"), param("timeout_ms", "u64")],
            res_ty(vec_bin_ty()),
        );
        return;
    }
    if callee_name == ps::PROC_FS_WATCH_BACKEND && arguments.len() == 1 {
        register_sig(
            ps::PROC_FS_WATCH_BACKEND,
            vec![param("handle", "u64")],
            res_ty(plain("String")),
        );
        return;
    }
    if callee_name == ps::PROC_FS_WATCH_PLATFORM_INFO && arguments.is_empty() {
        register_sig(ps::PROC_FS_WATCH_PLATFORM_INFO, vec![], res_ty(plain("String")));
        return;
    }
    if callee_name == ps::PROC_FS_WATCH_WATCHED_COUNT && arguments.len() == 1 {
        register_sig(
            ps::PROC_FS_WATCH_WATCHED_COUNT,
            vec![param("handle", "u64")],
            res_ty(plain("u64")),
        );
        return;
    }
    if callee_name == ps::PROC_FS_WATCH_INJECT_OVERFLOW && arguments.len() == 1 {
        register_sig(
            ps::PROC_FS_WATCH_INJECT_OVERFLOW,
            vec![param("handle", "u64")],
            res_ty(plain("bool")),
        );
        return;
    }
    if callee_name == ps::PROC_FS_WATCH_CLOSE && arguments.len() == 1 {
        register_sig(
            ps::PROC_FS_WATCH_CLOSE,
            vec![param("handle", "u64")],
            res_ty(plain("bool")),
        );
        return;
    }

    let (base, has_timeout) = match celc_parser::runtime_primitives::timeout_base(callee_name) {
        Some(b) => (b, true),
        None => (callee_name, false),
    };

    match base {
        "std::net::tcp_listen" => {
            if !has_timeout {
                arguments.push(Expr::UnsignedInteger(u64::MAX));
            }
            register_sig(
                ps::PROC_TCP_LISTEN,
                vec![param("addr", "String"), param("timeout_ms", "u64")],
                res_ty(plain("u64")),
            );
            **callee = Expr::Variable(ps::PROC_TCP_LISTEN.into());
        }
        "std::net::tcp_connect" => {
            if !has_timeout {
                arguments.push(Expr::UnsignedInteger(u64::MAX));
            }
            register_sig(
                ps::PROC_TCP_CONNECT,
                vec![param("addr", "String"), param("timeout_ms", "u64")],
                res_ty(plain("u64")),
            );
            **callee = Expr::Variable(ps::PROC_TCP_CONNECT.into());
        }
        "std::net::tcp_accept" | "std::net::tcp_accept_or_shutdown" => {
            if !has_timeout {
                arguments.push(Expr::UnsignedInteger(u64::MAX));
            }
            register_sig(
                ps::PROC_TCP_ACCEPT,
                vec![param("listener", "u64"), param("timeout_ms", "u64")],
                res_ty(plain("u64")),
            );
            **callee = Expr::Variable(ps::PROC_TCP_ACCEPT.into());
        }
        "std::net::tcp_read" | "std::net::tcp_read_or_shutdown" => {
            if !has_timeout {
                arguments.push(Expr::UnsignedInteger(u64::MAX));
            }
            register_sig(
                ps::PROC_TCP_READ,
                vec![
                    param("socket", "u64"),
                    param("max_bytes", "u64"),
                    param("timeout_ms", "u64"),
                ],
                res_ty(plain("Binary")),
            );
            **callee = Expr::Variable(ps::PROC_TCP_READ.into());
        }
        "std::net::tcp_read_exact" | "std::net::tcp_read_exact_or_shutdown" => {
            if !has_timeout {
                arguments.push(Expr::UnsignedInteger(u64::MAX));
            }
            register_sig(
                ps::PROC_TCP_READ_EXACT,
                vec![
                    param("socket", "u64"),
                    param("bytes", "u64"),
                    param("timeout_ms", "u64"),
                ],
                res_ty(plain("Binary")),
            );
            **callee = Expr::Variable(ps::PROC_TCP_READ_EXACT.into());
        }
        "std::net::tcp_read_line"
        | "std::net::tcp_read_line_or_shutdown"
        | "std::net::tcp_read_frame2"
        | "std::net::tcp_read_frame2_or_shutdown"
        | "std::net::tcp_read_frame"
        | "std::net::tcp_read_frame_or_shutdown" => {
            let mode_code = if base.contains("line") {
                1u64
            } else if base.contains("frame2") {
                2u64
            } else {
                4u64
            };
            if arguments.len() >= 2 {
                let sock = arguments[0].clone();
                let max_b = arguments[1].clone();
                let t_ms = if has_timeout && arguments.len() >= 3 {
                    arguments[2].clone()
                } else {
                    Expr::UnsignedInteger(u64::MAX)
                };
                *arguments = vec![
                    sock,
                    Expr::UnsignedInteger(mode_code),
                    Expr::BinaryLiteral(Vec::new()),
                    max_b,
                    t_ms,
                ];
                register_sig(
                    ps::PROC_TCP_READ_PACKET,
                    vec![
                        param("socket", "u64"),
                        param("mode_code", "u64"),
                        param("delim", "Binary"),
                        param("max_bytes", "u64"),
                        param("timeout_ms", "u64"),
                    ],
                    res_ty(opt_bin()),
                );
                **callee = Expr::Variable(ps::PROC_TCP_READ_PACKET.into());
            }
        }
        "std::net::tcp_read_until" | "std::net::tcp_read_until_or_shutdown" => {
            if arguments.len() >= 3 {
                let sock = arguments[0].clone();
                let delim = arguments[1].clone();
                let max_b = arguments[2].clone();
                let t_ms = if has_timeout && arguments.len() >= 4 {
                    arguments[3].clone()
                } else {
                    Expr::UnsignedInteger(u64::MAX)
                };
                *arguments = vec![sock, Expr::UnsignedInteger(8), delim, max_b, t_ms];
                register_sig(
                    ps::PROC_TCP_READ_PACKET,
                    vec![
                        param("socket", "u64"),
                        param("mode_code", "u64"),
                        param("delim", "Binary"),
                        param("max_bytes", "u64"),
                        param("timeout_ms", "u64"),
                    ],
                    res_ty(opt_bin()),
                );
                **callee = Expr::Variable(ps::PROC_TCP_READ_PACKET.into());
            }
        }
        "std::net::tcp_write" => {
            if !has_timeout {
                arguments.push(Expr::UnsignedInteger(u64::MAX));
            }
            register_sig(
                ps::PROC_TCP_WRITE,
                vec![
                    param("socket", "u64"),
                    param("bytes", "Binary"),
                    param("timeout_ms", "u64"),
                ],
                res_ty(plain("u64")),
            );
            **callee = Expr::Variable(ps::PROC_TCP_WRITE.into());
        }
        "std::net::tcp_write_line" | "std::net::tcp_write_frame2" | "std::net::tcp_write_frame" => {
            let mode_code = if base.contains("line") {
                1u64
            } else if base.contains("frame2") {
                2u64
            } else {
                4u64
            };
            if arguments.len() >= 2 {
                let sock = arguments[0].clone();
                let bytes = arguments[1].clone();
                let t_ms = if has_timeout && arguments.len() >= 3 {
                    arguments[2].clone()
                } else {
                    Expr::UnsignedInteger(u64::MAX)
                };
                *arguments = vec![sock, Expr::UnsignedInteger(mode_code), bytes, t_ms];
                register_sig(
                    ps::PROC_TCP_WRITE_PACKET,
                    vec![
                        param("socket", "u64"),
                        param("mode_code", "u64"),
                        param("bytes", "Binary"),
                        param("timeout_ms", "u64"),
                    ],
                    res_ty(plain("u64")),
                );
                **callee = Expr::Variable(ps::PROC_TCP_WRITE_PACKET.into());
            }
        }
        "std::net::tcp_close" => {
            arguments.truncate(1);
            register_sig(
                ps::PROC_TCP_CLOSE,
                vec![param("socket", "u64")],
                res_ty(plain("bool")),
            );
            **callee = Expr::Variable(ps::PROC_TCP_CLOSE.into());
        }
        "std::net::tcp_local_addr" => {
            arguments.truncate(1);
            register_sig(
                ps::PROC_TCP_LOCAL_ADDR,
                vec![param("socket", "u64")],
                res_ty(plain("String")),
            );
            **callee = Expr::Variable(ps::PROC_TCP_LOCAL_ADDR.into());
        }
        "std::net::tcp_peer_addr" => {
            arguments.truncate(1);
            register_sig(
                ps::PROC_TCP_PEER_ADDR,
                vec![param("socket", "u64")],
                res_ty(plain("String")),
            );
            **callee = Expr::Variable(ps::PROC_TCP_PEER_ADDR.into());
        }
        "std::net::tcp_nodelay" => {
            arguments.truncate(1);
            register_sig(
                ps::PROC_TCP_NODELAY,
                vec![param("socket", "u64")],
                res_ty(plain("bool")),
            );
            **callee = Expr::Variable(ps::PROC_TCP_NODELAY.into());
        }
        "std::net::tcp_set_nodelay" => {
            arguments.truncate(2);
            register_sig(
                ps::PROC_TCP_SET_NODELAY,
                vec![param("socket", "u64"), param("enabled", "bool")],
                res_ty(plain("bool")),
            );
            **callee = Expr::Variable(ps::PROC_TCP_SET_NODELAY.into());
        }
        "std::net::tcp_set_active" if arguments.len() == 5 => {
            register_sig(
                ps::PROC_TCP_SET_ACTIVE,
                vec![
                    param("socket", "u64"),
                    param("mode", "u64"),
                    param("count", "u64"),
                    param("packet_code", "u64"),
                    param("max_bytes", "u64"),
                ],
                res_ty(plain("bool")),
            );
            **callee = Expr::Variable(ps::PROC_TCP_SET_ACTIVE.into());
        }
        "std::net::tcp_write_vectored" if arguments.len() >= 2 => {
            if !has_timeout {
                arguments.push(Expr::UnsignedInteger(u64::MAX));
            }
            register_sig(
                ps::PROC_TCP_WRITE_VECTORED,
                vec![
                    Parameter {
                        name: "socket".into(),
                        ty: plain("u64"),
                    },
                    Parameter {
                        name: "chunks".into(),
                        ty: Type {
                            name: "Vec".into(),
                            arguments: vec![plain("Binary")],
                        },
                    },
                    param("timeout_ms", "u64"),
                ],
                res_ty(plain("u64")),
            );
            **callee = Expr::Variable(ps::PROC_TCP_WRITE_VECTORED.into());
        }
        "std::net::tls_listen" if arguments.len() >= 3 => {
            arguments.truncate(3);
            arguments.push(Expr::String(String::new()));
            register_sig(
                ps::PROC_TLS_LISTEN,
                vec![
                    param("addr", "String"),
                    param("cert", "String"),
                    param("key", "String"),
                    param("alpn", "String"),
                ],
                res_ty(plain("u64")),
            );
            **callee = Expr::Variable(ps::PROC_TLS_LISTEN.into());
        }
        "std::net::tls_connect" if arguments.len() >= 2 => {
            let addr = arguments[0].clone();
            let sni = arguments[1].clone();
            let t_ms = if has_timeout && arguments.len() >= 3 {
                arguments[2].clone()
            } else {
                Expr::UnsignedInteger(u64::MAX)
            };
            *arguments = vec![
                addr,
                sni,
                Expr::String(String::new()),
                Expr::Boolean(false),
                Expr::String(String::new()),
                t_ms,
            ];
            register_sig(
                ps::PROC_TLS_CONNECT,
                vec![
                    param("addr", "String"),
                    param("server_name", "String"),
                    param("ca", "String"),
                    param("verify_none", "bool"),
                    param("alpn", "String"),
                    param("timeout_ms", "u64"),
                ],
                res_ty(plain("u64")),
            );
            **callee = Expr::Variable(ps::PROC_TLS_CONNECT.into());
        }
        "std::net::tls_connect_with_ca" if arguments.len() >= 3 => {
            let addr = arguments[0].clone();
            let sni = arguments[1].clone();
            let ca = arguments[2].clone();
            let t_ms = if has_timeout && arguments.len() >= 4 {
                arguments[3].clone()
            } else {
                Expr::UnsignedInteger(u64::MAX)
            };
            *arguments = vec![
                addr,
                sni,
                ca,
                Expr::Boolean(false),
                Expr::String(String::new()),
                t_ms,
            ];
            register_sig(
                ps::PROC_TLS_CONNECT,
                vec![
                    param("addr", "String"),
                    param("server_name", "String"),
                    param("ca", "String"),
                    param("verify_none", "bool"),
                    param("alpn", "String"),
                    param("timeout_ms", "u64"),
                ],
                res_ty(plain("u64")),
            );
            **callee = Expr::Variable(ps::PROC_TLS_CONNECT.into());
        }
        "std::net::resolve" if arguments.len() >= 2 => {
            if !has_timeout {
                arguments.push(Expr::UnsignedInteger(u64::MAX));
            }
            register_sig(
                ps::PROC_DNS_RESOLVE,
                vec![
                    param("host", "String"),
                    param("port", "u64"),
                    param("timeout_ms", "u64"),
                ],
                res_ty(plain("Binary")),
            );
            **callee = Expr::Variable("__cel_dns_resolve_vec".into());
        }
        "std::http3::listen" if arguments.len() >= 3 => {
            arguments.truncate(3);
            register_sig(
                ps::PROC_H3_LISTEN,
                vec![
                    param("addr", "String"),
                    param("cert", "String"),
                    param("key", "String"),
                ],
                res_ty(plain("u64")),
            );
            **callee = Expr::Variable(ps::PROC_H3_LISTEN.into());
        }
        "std::http3::local_addr" if !arguments.is_empty() => {
            arguments.truncate(1);
            register_sig(
                ps::PROC_H3_LOCAL_ADDR,
                vec![param("listener", "u64")],
                res_ty(plain("String")),
            );
            **callee = Expr::Variable(ps::PROC_H3_LOCAL_ADDR.into());
        }
        "std::http3::close" if !arguments.is_empty() => {
            arguments.truncate(1);
            register_sig(
                ps::PROC_H3_CLOSE,
                vec![param("handle", "u64")],
                res_ty(plain("bool")),
            );
            **callee = Expr::Variable(ps::PROC_H3_CLOSE.into());
        }
        "std::http3::connect" if arguments.len() >= 3 => {
            let addr = arguments[0].clone();
            let sni = arguments[1].clone();
            let ca = arguments[2].clone();
            let t_ms = if has_timeout && arguments.len() >= 4 {
                arguments[3].clone()
            } else {
                Expr::UnsignedInteger(u64::MAX)
            };
            *arguments = vec![addr, sni, ca, Expr::Boolean(false), t_ms];
            register_sig(
                ps::PROC_H3_CONNECT,
                vec![
                    param("addr", "String"),
                    param("server_name", "String"),
                    param("ca", "String"),
                    param("verify_none", "bool"),
                    param("timeout_ms", "u64"),
                ],
                res_ty(plain("u64")),
            );
            **callee = Expr::Variable(ps::PROC_H3_CONNECT.into());
        }
        "std::http3::accept" if !arguments.is_empty() => {
            if !has_timeout {
                arguments.push(Expr::UnsignedInteger(u64::MAX));
            }
            register_sig(
                ps::PROC_H3_ACCEPT,
                vec![param("listener", "u64"), param("timeout_ms", "u64")],
                res_ty(plain("u64")),
            );
            **callee = Expr::Variable(ps::PROC_H3_ACCEPT.into());
        }
        "std::http3::accept_request" if !arguments.is_empty() => {
            if !has_timeout {
                arguments.push(Expr::UnsignedInteger(u64::MAX));
            }
            register_sig(
                ps::PROC_H3_ACCEPT_REQUEST,
                vec![param("session", "u64"), param("timeout_ms", "u64")],
                res_ty(plain("u64")),
            );
            **callee = Expr::Variable(ps::PROC_H3_ACCEPT_REQUEST.into());
        }
        "std::http3::read_request" if !arguments.is_empty() => {
            if !has_timeout {
                arguments.push(Expr::UnsignedInteger(u64::MAX));
            }
            register_sig(
                ps::PROC_H3_READ_REQUEST,
                vec![param("request", "u64"), param("timeout_ms", "u64")],
                res_ty(Type {
                    name: "Vec".into(),
                    arguments: vec![plain("Binary")],
                }),
            );
            **callee = Expr::Variable(ps::PROC_H3_READ_REQUEST.into());
        }
        "std::http3::respond" if arguments.len() >= 4 => {
            if !has_timeout {
                arguments.push(Expr::UnsignedInteger(u64::MAX));
            }
            register_sig(
                ps::PROC_H3_RESPOND,
                vec![
                    param("request", "u64"),
                    param("status", "u64"),
                    Parameter {
                        name: "headers".into(),
                        ty: Type {
                            name: "Vec".into(),
                            arguments: vec![plain("Binary")],
                        },
                    },
                    param("body", "Binary"),
                    param("timeout_ms", "u64"),
                ],
                res_ty(plain("bool")),
            );
            **callee = Expr::Variable(ps::PROC_H3_RESPOND.into());
        }
        "std::http3::request" if arguments.len() >= 5 => {
            if !has_timeout {
                arguments.push(Expr::UnsignedInteger(u64::MAX));
            }
            register_sig(
                ps::PROC_H3_REQUEST,
                vec![
                    param("session", "u64"),
                    param("method", "String"),
                    param("uri", "String"),
                    Parameter {
                        name: "headers".into(),
                        ty: Type {
                            name: "Vec".into(),
                            arguments: vec![plain("Binary")],
                        },
                    },
                    param("body", "Binary"),
                    param("timeout_ms", "u64"),
                ],
                res_ty(Type {
                    name: "Vec".into(),
                    arguments: vec![plain("Binary")],
                }),
            );
            **callee = Expr::Variable(ps::PROC_H3_REQUEST.into());
        }
        "std::udp::open" if arguments.len() >= 2 => {
            arguments.truncate(2);
            register_sig(
                ps::PROC_UDP_OPEN,
                vec![param("port", "u64"), param("ip", "String")],
                res_ty(plain("u64")),
            );
            **callee = Expr::Variable(ps::PROC_UDP_OPEN.into());
        }
        "std::udp::local_addr" if !arguments.is_empty() => {
            arguments.truncate(1);
            register_sig(
                ps::PROC_UDP_LOCAL_ADDR,
                vec![param("socket", "u64")],
                res_ty(Type {
                    name: TUPLE_TYPE.into(),
                    arguments: vec![plain("String"), plain("u64")],
                }),
            );
            **callee = Expr::Variable(ps::PROC_UDP_LOCAL_ADDR.into());
        }
        "std::udp::send" if arguments.len() >= 4 => {
            if !has_timeout {
                arguments.push(Expr::UnsignedInteger(u64::MAX));
            }
            register_sig(
                ps::PROC_UDP_SEND,
                vec![
                    param("socket", "u64"),
                    param("ip", "String"),
                    param("port", "u64"),
                    param("data", "Binary"),
                    param("timeout_ms", "u64"),
                ],
                res_ty(plain("u64")),
            );
            **callee = Expr::Variable(ps::PROC_UDP_SEND.into());
        }
        "std::udp::recv" if arguments.len() >= 2 => {
            if !has_timeout {
                arguments.push(Expr::UnsignedInteger(u64::MAX));
            }
            register_sig(
                ps::PROC_UDP_RECV,
                vec![
                    param("socket", "u64"),
                    param("limit", "u64"),
                    param("timeout_ms", "u64"),
                ],
                res_ty(Type {
                    name: TUPLE_TYPE.into(),
                    arguments: vec![plain("String"), plain("u64"), plain("Binary")],
                }),
            );
            **callee = Expr::Variable(ps::PROC_UDP_RECV.into());
        }
        "std::udp::close" if !arguments.is_empty() => {
            arguments.truncate(1);
            register_sig(
                ps::PROC_UDP_CLOSE,
                vec![param("socket", "u64")],
                res_ty(plain("bool")),
            );
            **callee = Expr::Variable(ps::PROC_UDP_CLOSE.into());
        }
        "std::fs_watch::open" if arguments.len() >= 3 => {
            arguments.truncate(3);
            register_sig(
                ps::PROC_FS_WATCH_OPEN,
                vec![param("mode", "String"), param("debounce_ms", "u64"), param("poll_interval_ms", "u64")],
                res_ty(plain("u64")),
            );
            **callee = Expr::Variable(ps::PROC_FS_WATCH_OPEN.into());
        }
        "std::fs_watch::set_filter" if arguments.len() >= 3 => {
            arguments.truncate(3);
            register_sig(
                ps::PROC_FS_WATCH_SET_FILTER,
                vec![param("handle", "u64"), param("flags", "u64"), Parameter { name: "rules".into(), ty: vec_str_ty() }],
                res_ty(plain("bool")),
            );
            **callee = Expr::Variable(ps::PROC_FS_WATCH_SET_FILTER.into());
        }
        "std::fs_watch::watch" if arguments.len() >= 3 => {
            arguments.truncate(3);
            register_sig(
                ps::PROC_FS_WATCH_WATCH,
                vec![param("handle", "u64"), param("path", "String"), param("recursive", "bool")],
                res_ty(plain("bool")),
            );
            **callee = Expr::Variable(ps::PROC_FS_WATCH_WATCH.into());
        }
        "std::fs_watch::unwatch" if arguments.len() >= 2 => {
            arguments.truncate(2);
            register_sig(
                ps::PROC_FS_WATCH_UNWATCH,
                vec![param("handle", "u64"), param("path", "String")],
                res_ty(plain("bool")),
            );
            **callee = Expr::Variable(ps::PROC_FS_WATCH_UNWATCH.into());
        }
        "std::fs_watch::recv" if !arguments.is_empty() => {
            if !has_timeout {
                arguments.push(Expr::UnsignedInteger(u64::MAX));
            }
            register_sig(
                ps::PROC_FS_WATCH_RECV,
                vec![param("handle", "u64"), param("timeout_ms", "u64")],
                res_ty(vec_bin_ty()),
            );
            **callee = Expr::Variable(ps::PROC_FS_WATCH_RECV.into());
        }
        "std::fs_watch::backend" if !arguments.is_empty() => {
            arguments.truncate(1);
            register_sig(
                ps::PROC_FS_WATCH_BACKEND,
                vec![param("handle", "u64")],
                res_ty(plain("String")),
            );
            **callee = Expr::Variable(ps::PROC_FS_WATCH_BACKEND.into());
        }
        "std::fs_watch::platform_info" => {
            arguments.clear();
            register_sig(ps::PROC_FS_WATCH_PLATFORM_INFO, vec![], res_ty(plain("String")));
            **callee = Expr::Variable(ps::PROC_FS_WATCH_PLATFORM_INFO.into());
        }
        "std::fs_watch::watched_count" if !arguments.is_empty() => {
            arguments.truncate(1);
            register_sig(
                ps::PROC_FS_WATCH_WATCHED_COUNT,
                vec![param("handle", "u64")],
                res_ty(plain("u64")),
            );
            **callee = Expr::Variable(ps::PROC_FS_WATCH_WATCHED_COUNT.into());
        }
        "std::fs_watch::inject_overflow" if !arguments.is_empty() => {
            arguments.truncate(1);
            register_sig(
                ps::PROC_FS_WATCH_INJECT_OVERFLOW,
                vec![param("handle", "u64")],
                res_ty(plain("bool")),
            );
            **callee = Expr::Variable(ps::PROC_FS_WATCH_INJECT_OVERFLOW.into());
        }
        "std::fs_watch::close" if !arguments.is_empty() => {
            arguments.truncate(1);
            register_sig(
                ps::PROC_FS_WATCH_CLOSE,
                vec![param("handle", "u64")],
                res_ty(plain("bool")),
            );
            **callee = Expr::Variable(ps::PROC_FS_WATCH_CLOSE.into());
        }
        _ => {}
    }
}

