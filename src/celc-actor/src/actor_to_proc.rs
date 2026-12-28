//! Phase 4.2: Lower legacy `.cer` `actor Name { state { ... } on Handler(...) { ... } }`
//! declarations directly onto the C1M `cel-proc` monomorphized `gen_server` runtime.
//!
//! Preserves 100% source compatibility for standard stateful actors (`spawn`, `call`, `send`,
//! `send_after`, `cancel_timer`, `stop`, `self`, `link`, `unlink`, constructor arguments,
//! mutable `state.field`, ETS, atomics, process dictionary, and inline `std::table` point ops)
//! while executing with `(0, 0)` stackless Cranelift JIT fallbacks on `cel-proc`.
//! Programs using `ScheduledActor`-specific features (`Owned<T>`, `Heap<T>`, `ChildRef`
//! supervision trees, `RemoteRef` distributed nodes, `RequestRef` futures, hot `code_change`,
//! or legacy `on TcpEvent`) transparently return `Ok(None)` so embedder/service paths remain intact.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use celc_parser::proc_syntax as ps;
use celc_parser::runtime_primitives::{actor_operation, direct_callee, ActorOperation as Kind};
use celc_parser::{
    tuple_field, Actor, EnumDecl, EnumVariant, Expr, Function, Item, MatchArm, Parameter, Pattern,
    Program, Statement, StructDecl, Type, TypeDecl, TUPLE_TYPE, VOID_TYPE,
};

const GEN_PREFIX: &str = "_cel_actor_";
const TYPE_PREFIX: &str = "_CelActor";
const FROM_ANY_TYPE: &str = "_CelActorFromAny";
const PROC_EXIT_REASON_TYPE: &str = "__cel_proc_ExitReason";

fn plain(name: &str) -> Type {
    Type {
        name: name.into(),
        arguments: Vec::new(),
    }
}

fn tuple_ty(elems: Vec<Type>) -> Type {
    Type {
        name: TUPLE_TYPE.into(),
        arguments: elems,
    }
}

fn tuple_expr(elems: Vec<Expr>) -> Expr {
    let arity = elems.len();
    Expr::Record {
        name: TUPLE_TYPE.into(),
        fields: elems
            .into_iter()
            .enumerate()
            .map(|(i, e)| (tuple_field(arity, i), e))
            .collect(),
    }
}

fn mk_call(name: &str, arguments: Vec<Expr>) -> Expr {
    Expr::Call {
        callee: Box::new(Expr::Variable(name.into())),
        arguments,
    }
}

fn bare(mut e: &Expr) -> &Expr {
    while let Expr::Group(inner) = e {
        e = inner;
    }
    e
}

fn is_disallowed_type(ty: &Type, actor_names: &BTreeSet<String>, type_params: &BTreeSet<String>) -> bool {
    if type_params.contains(&ty.name) {
        return false;
    }
    if matches!(
        ty.name.as_str(),
        "Owned"
            | "Heap"
            | "Shared"
            | "ChildRef"
            | "RemoteRef"
            | "RemoteMonitorRef"
            | "NodeMonitorRef"
            | "MonitorRef"
            | "RequestRef"
            | "Ref"
            | "SupervisionInfo"
            | "ChildInfo"
            | "NodeInfo"
            | "NodeDown"
            | "RemoteActorDown"
            | "ActorExit"
            | "ActorExitSignal"
    ) {
        return true;
    }
    if ty.name == "ActorRef" {
        if ty.arguments.len() != 1 {
            return true;
        }
        let target = &ty.arguments[0];
        if !target.arguments.is_empty() || !actor_names.contains(&target.name) {
            return true;
        }
        return false;
    }
    ty.arguments
        .iter()
        .any(|arg| is_disallowed_type(arg, actor_names, type_params))
}

fn is_supported_std_callee(name: &str) -> bool {
    if !name.starts_with("std::") {
        return true;
    }
    if celc_async_mir::owned::table_point(name).is_some() {
        return true;
    }
    if name.starts_with("std::text::")
        || name.starts_with("std::json::")
        || name.starts_with("std::term::")
        || name.starts_with("std::base64::")
        || name.starts_with("std::hex::")
        || name.starts_with("std::hash::")
        || name.starts_with("std::crypto::")
        || name.starts_with("std::compress::")
        || name.starts_with("std::regex::")
        || name.starts_with("std::math::")
        || name.starts_with("std::fmt::")
    {
        return true;
    }
    matches!(
        name,
        "std::net::tcp_listen"
            | "std::net::tcp_listen_timeout"
            | "std::net::tcp_connect"
            | "std::net::tcp_connect_timeout"
            | "std::net::tcp_accept"
            | "std::net::tcp_accept_timeout"
            | "std::net::tcp_accept_or_shutdown"
            | "std::net::tcp_accept_or_shutdown_timeout"
            | "std::net::tcp_read"
            | "std::net::tcp_read_timeout"
            | "std::net::tcp_read_or_shutdown"
            | "std::net::tcp_read_or_shutdown_timeout"
            | "std::net::tcp_read_exact"
            | "std::net::tcp_read_exact_timeout"
            | "std::net::tcp_read_exact_or_shutdown"
            | "std::net::tcp_read_exact_or_shutdown_timeout"
            | "std::net::tcp_read_line"
            | "std::net::tcp_read_line_timeout"
            | "std::net::tcp_read_line_or_shutdown"
            | "std::net::tcp_read_line_or_shutdown_timeout"
            | "std::net::tcp_read_frame2"
            | "std::net::tcp_read_frame2_timeout"
            | "std::net::tcp_read_frame2_or_shutdown"
            | "std::net::tcp_read_frame2_or_shutdown_timeout"
            | "std::net::tcp_read_frame"
            | "std::net::tcp_read_frame_timeout"
            | "std::net::tcp_read_frame_or_shutdown"
            | "std::net::tcp_read_frame_or_shutdown_timeout"
            | "std::net::tcp_read_until"
            | "std::net::tcp_read_until_timeout"
            | "std::net::tcp_read_until_or_shutdown"
            | "std::net::tcp_read_until_or_shutdown_timeout"
            | "std::net::tcp_write"
            | "std::net::tcp_write_timeout"
            | "std::net::tcp_write_line"
            | "std::net::tcp_write_line_timeout"
            | "std::net::tcp_write_frame2"
            | "std::net::tcp_write_frame2_timeout"
            | "std::net::tcp_write_frame"
            | "std::net::tcp_write_frame_timeout"
            | "std::net::tcp_close"
            | "std::net::tcp_close_timeout"
            | "std::net::tcp_local_addr"
            | "std::net::tcp_local_addr_timeout"
            | "std::net::tcp_peer_addr"
            | "std::net::tcp_peer_addr_timeout"
            | "std::net::tcp_nodelay"
            | "std::net::tcp_nodelay_timeout"
            | "std::net::tcp_set_nodelay"
            | "std::net::tcp_set_nodelay_timeout"
            | "std::net::tcp_set_active"
    )
}

fn check_expr_eligible(expr: &Expr) -> bool {
    match expr {
        Expr::Variable(v) => {
            !(v.starts_with(GEN_PREFIX)
                || v.starts_with(TYPE_PREFIX)
                || v.starts_with("__cel_select_"))
        }
        Expr::Call { callee, arguments } => {
            if let Some(name) = direct_callee(callee) {
                if name == "receive_call" || name.starts_with(GEN_PREFIX) || name.starts_with(TYPE_PREFIX) {
                    return false;
                }
                if let Some(op) = actor_operation(name) {
                    let supported = matches!(
                        op,
                        Kind::Spawn
                            | Kind::Call
                            | Kind::Send
                            | Kind::SendAfter
                            | Kind::CancelTimer
                            | Kind::Stop
                            | Kind::SelfRef
                            | Kind::Link
                            | Kind::Unlink
                    );
                    if !supported {
                        return false;
                    }
                } else if !is_supported_std_callee(name) {
                    return false;
                }
            }
            if !check_expr_eligible(callee) {
                return false;
            }
            arguments.iter().all(check_expr_eligible)
        }
        Expr::Unary { operand, .. } | Expr::Field { base: operand, .. } | Expr::Group(operand) => {
            check_expr_eligible(operand)
        }
        Expr::Typed { ty, expression } => {
            !matches!(ty.name.as_str(), "Owned" | "Heap" | "Shared" | "RequestRef" | "Ref")
                && check_expr_eligible(expression)
        }
        Expr::Binary { left, right, .. }
        | Expr::Index {
            base: left,
            index: right,
        } => check_expr_eligible(left) && check_expr_eligible(right),
        Expr::Slice { base, start, end } => {
            check_expr_eligible(base)
                && start.as_deref().is_none_or(check_expr_eligible)
                && end.as_deref().is_none_or(check_expr_eligible)
        }
        Expr::Record { name, fields } => {
            !name.starts_with(TYPE_PREFIX) && fields.iter().all(|(_, v)| check_expr_eligible(v))
        }
        Expr::Array(items) => items.iter().all(check_expr_eligible),
        Expr::Case { scrutinee, arms } => {
            check_expr_eligible(scrutinee) && arms.iter().all(|a| check_stmts_eligible(&a.body))
        }
        _ => {
            let mut ok = true;
            let mut cloned = expr.clone();
            celc_parser::ast_walk::children(&mut cloned, &mut |c| {
                if !check_expr_eligible(c) {
                    ok = false;
                }
            });
            ok
        }
    }
}

fn check_stmts_eligible(stmts: &[Statement]) -> bool {
    for st in stmts {
        match st {
            Statement::Let { name, value, .. } => {
                if name.starts_with(GEN_PREFIX) || !check_expr_eligible(value) {
                    return false;
                }
            }
            Statement::Expr(e) | Statement::Return(Some(e)) => {
                if !check_expr_eligible(e) {
                    return false;
                }
            }
            Statement::Block(b) => {
                if !check_stmts_eligible(b) {
                    return false;
                }
            }
            Statement::If {
                condition,
                then_body,
                else_body,
            } => {
                if !check_expr_eligible(condition)
                    || !check_stmts_eligible(then_body)
                    || !check_stmts_eligible(else_body)
                {
                    return false;
                }
            }
            Statement::While { condition, body } => {
                if !check_expr_eligible(condition) || !check_stmts_eligible(body) {
                    return false;
                }
            }
            Statement::For { name, iterable, body } => {
                if name.starts_with(GEN_PREFIX)
                    || !check_expr_eligible(iterable)
                    || !check_stmts_eligible(body)
                {
                    return false;
                }
            }
            Statement::Match { scrutinee, arms } => {
                if !check_expr_eligible(scrutinee)
                    || !arms.iter().all(|a| check_stmts_eligible(&a.body))
                {
                    return false;
                }
            }
            Statement::Return(None) | Statement::Break | Statement::Continue => {}
        }
    }
    true
}

fn is_eligible(program: &Program, actors: &BTreeMap<String, Actor>) -> bool {
    if actors.is_empty() || !program.imports.is_empty() {
        return false;
    }
    if celc_async_mir::shared::needed(program) {
        return false;
    }
    if crate::proc_lower::has_source_proc_ops(program) || crate::proc_lower::uses_proc_runtime(program) {
        // Mixed programs already containing raw C1M process ops and legacy `actor` blocks stay on existing validation
        return false;
    }
    let actor_names: BTreeSet<String> = actors.keys().cloned().collect();

    for actor in actors.values() {
        if actor.name.starts_with("__cel_")
            || actor.name.starts_with(TYPE_PREFIX)
            || !actor.type_params.is_empty()
            || !actor.where_clause.is_empty()
            || !actor.upgrades.is_empty()
        {
            return false;
        }
        for p in &actor.params {
            if is_disallowed_type(&p.ty, &actor_names, &BTreeSet::new()) {
                return false;
            }
        }
        for f in &actor.state {
            if is_disallowed_type(&f.ty, &actor_names, &BTreeSet::new())
                || !check_expr_eligible(&f.initial)
            {
                return false;
            }
        }
        let mut seen_handlers = BTreeSet::new();
        for h in &actor.handlers {
            if h.name == "TcpEvent"
                || h.name.starts_with("__cel_")
                || !h.type_params.is_empty()
                || !seen_handlers.insert(h.name.clone())
            {
                return false;
            }
            for p in &h.params {
                if is_disallowed_type(&p.ty, &actor_names, &BTreeSet::new()) {
                    return false;
                }
            }
            if let Some(out) = &h.output {
                if is_disallowed_type(out, &actor_names, &BTreeSet::new()) {
                    return false;
                }
            }
            if !check_stmts_eligible(&h.body) {
                return false;
            }
        }
    }

    for td in &program.types {
        match td {
            TypeDecl::Struct(s) => {
                if s.name.starts_with(TYPE_PREFIX) {
                    return false;
                }
                let tps: BTreeSet<String> = s.type_params.iter().cloned().collect();
                if s.fields
                    .iter()
                    .any(|f| is_disallowed_type(&f.ty, &actor_names, &tps))
                {
                    return false;
                }
            }
            TypeDecl::Enum(e) => {
                if e.name.starts_with(TYPE_PREFIX) {
                    return false;
                }
                let tps: BTreeSet<String> = e.type_params.iter().cloned().collect();
                if e.variants.iter().any(|v| {
                    v.payload
                        .as_ref()
                        .is_some_and(|t| is_disallowed_type(t, &actor_names, &tps))
                }) {
                    return false;
                }
            }
        }
    }

    for imp in &program.impls {
        for m in &imp.methods {
            let tps: BTreeSet<String> = m.type_params.iter().cloned().collect();
            if m.params
                .iter()
                .any(|p| is_disallowed_type(&p.ty, &actor_names, &tps))
                || m.output
                    .as_ref()
                    .is_some_and(|t| is_disallowed_type(t, &actor_names, &tps))
                || !check_stmts_eligible(&m.body)
            {
                return false;
            }
        }
    }

    for item in &program.items {
        if let Item::Function(f) = item {
            if f.name.starts_with(GEN_PREFIX) {
                return false;
            }
            let tps: BTreeSet<String> = f.type_params.iter().cloned().collect();
            // Do not lower generic functions that take or return `ActorRef<...>` before monomorphization
            if !tps.is_empty()
                && (f.params.iter().any(|p| mentions_actor_ref(&p.ty))
                    || f.output.as_ref().is_some_and(mentions_actor_ref))
            {
                return false;
            }
            if f.params
                .iter()
                .any(|p| is_disallowed_type(&p.ty, &actor_names, &tps))
                || f.output
                    .as_ref()
                    .is_some_and(|t| is_disallowed_type(t, &actor_names, &tps))
                || !check_stmts_eligible(&f.body)
            {
                return false;
            }
        }
    }

    true
}

fn mentions_actor_ref(ty: &Type) -> bool {
    ty.name == "ActorRef" || ty.arguments.iter().any(mentions_actor_ref)
}

fn rewrite_type(ty: &Type, actor_names: &BTreeSet<String>) -> Type {
    if ty.name == "ActorRef" && ty.arguments.len() == 1 && actor_names.contains(&ty.arguments[0].name)
    {
        return plain(ps::PROC_PID_TYPE);
    }
    Type {
        name: ty.name.clone(),
        arguments: ty
            .arguments
            .iter()
            .map(|a| rewrite_type(a, actor_names))
            .collect(),
    }
}

#[derive(Clone, Default)]
struct LowerEnv {
    /// Maps local variable or `"state.<field>"` to target Actor name when known from `ActorRef<A>`.
    var_actors: HashMap<String, String>,
    /// Maps local `Option<ActorRef<A>>` variable or `"state.<field>"` to target Actor name `A`.
    opt_var_actors: HashMap<String, String>,
    /// Inside an Actor handler, maps `"state"` -> `"_cel_st"`.
    in_actor: Option<String>,
    /// Inside an Actor handler, carries `Some(rw_output)` so `return` and `?` (`try`) rewrite cleanly.
    handler_ret: Option<Option<Type>>,
}

fn stmt_list_always_returns(stmts: &[Statement]) -> bool {
    stmts.iter().any(|st| match st {
        Statement::Return(_) => true,
        Statement::Block(b) => stmt_list_always_returns(b),
        Statement::If {
            then_body,
            else_body,
            ..
        } => !else_body.is_empty()
            && stmt_list_always_returns(then_body)
            && stmt_list_always_returns(else_body),
        Statement::Match { arms, .. } => {
            !arms.is_empty() && arms.iter().all(|a| stmt_list_always_returns(&a.body))
        }
        _ => false,
    })
}

fn synth_dummy_expr(ty: &Type, decls: &[TypeDecl], depth: usize) -> Option<Expr> {
    if depth > 12 {
        return None;
    }
    match ty.name.as_str() {
        "u64" | "u32" | "u16" | "u8" | "u128" | "usize" => Some(Expr::UnsignedInteger(0)),
        "i64" | "i32" | "i16" | "i8" | "i128" | "isize" => Some(Expr::Integer(0)),
        "f64" | "f32" => Some(Expr::Float("0.0".into())),
        "bool" => Some(Expr::Boolean(false)),
        "char" => Some(Expr::Char('\0')),
        "String" => Some(Expr::String(String::new())),
        "atom" | "Atom" => Some(Expr::Atom("nil".into())),
        "Binary" => Some(Expr::BinaryLiteral(Vec::new())),
        "Vec" if ty.arguments.len() == 1 => Some(Expr::Array(Vec::new())),
        "Map" if ty.arguments.len() == 2 => Some(Expr::MapLiteral(Vec::new())),
        "Option" if ty.arguments.len() == 1 => Some(Expr::Variable("None".into())),
        "Result" if ty.arguments.len() == 2 => {
            if let Some(ok_v) = synth_dummy_expr(&ty.arguments[0], decls, depth + 1) {
                Some(mk_call("Ok", vec![ok_v]))
            } else {
                let err_v = synth_dummy_expr(&ty.arguments[1], decls, depth + 1)?;
                Some(mk_call("Err", vec![err_v]))
            }
        }
        TUPLE_TYPE => {
            let mut elems = Vec::with_capacity(ty.arguments.len());
            for a in &ty.arguments {
                elems.push(synth_dummy_expr(a, decls, depth + 1)?);
            }
            Some(tuple_expr(elems))
        }
        n if n == ps::PROC_PID_TYPE => Some(Expr::Record {
            name: ps::PROC_PID_TYPE.into(),
            fields: vec![("__cel_proc_raw".into(), Expr::UnsignedInteger(0))],
        }),
        n if n == ps::PROC_TIMER_REF_TYPE => Some(Expr::Record {
            name: ps::PROC_TIMER_REF_TYPE.into(),
            fields: vec![("__cel_proc_raw".into(), Expr::UnsignedInteger(0))],
        }),
        n if n == ps::PROC_MONITOR_REF_TYPE => Some(Expr::Record {
            name: ps::PROC_MONITOR_REF_TYPE.into(),
            fields: vec![("__cel_proc_raw".into(), Expr::UnsignedInteger(0))],
        }),
        custom if ty.arguments.is_empty() => {
            for td in decls {
                match td {
                    TypeDecl::Struct(s) if s.name == custom && s.type_params.is_empty() => {
                        let mut fields = Vec::with_capacity(s.fields.len());
                        for f in &s.fields {
                            fields.push((
                                f.name.clone(),
                                synth_dummy_expr(&f.ty, decls, depth + 1)?,
                            ));
                        }
                        return Some(Expr::Record {
                            name: s.name.clone(),
                            fields,
                        });
                    }
                    TypeDecl::Enum(e) if e.name == custom && e.type_params.is_empty() => {
                        if let Some(unit_v) = e.variants.iter().find(|v| v.payload.is_none()) {
                            return Some(Expr::Variable(format!("{}::{}", e.name, unit_v.name)));
                        }
                        for v in &e.variants {
                            if let Some(p) = &v.payload {
                                if let Some(pv) = synth_dummy_expr(p, decls, depth + 1) {
                                    return Some(mk_call(
                                        &format!("{}::{}", e.name, v.name),
                                        vec![pv],
                                    ));
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        _ => None,
    }
}

struct ActorLowerCtx {
    actors: BTreeMap<String, Actor>,
    actor_names: BTreeSet<String>,
}

impl ActorLowerCtx {
    fn actor_from_type(&self, ty: &Type) -> Option<String> {
        if ty.name == "ActorRef" && ty.arguments.len() == 1 {
            let a = &ty.arguments[0].name;
            if self.actor_names.contains(a) {
                return Some(a.clone());
            }
        }
        None
    }

    fn infer_receiver_actor(&self, expr: &Expr, env: &LowerEnv) -> Option<String> {
        match bare(expr) {
            Expr::Unary { operator, operand } if operator == "await" => {
                self.infer_receiver_actor(operand, env)
            }
            Expr::Variable(v) => env.var_actors.get(v).cloned(),
            Expr::Field { base, name } => {
                if matches!(bare(base), Expr::Variable(r) if r == "state" || r == "_cel_st") {
                    return env.var_actors.get(&format!("state.{name}")).cloned();
                }
                None
            }
            Expr::Call { callee, arguments } => {
                if let Some(op) = direct_callee(callee) {
                    if matches!(op, "spawn" | "self") {
                        if let Some(first) = arguments.first() {
                            match bare(first) {
                                Expr::Variable(a) if self.actor_names.contains(a) => {
                                    return Some(a.clone());
                                }
                                Expr::Call { callee: inner, .. } => {
                                    if let Expr::Variable(a) = bare(inner) {
                                        if self.actor_names.contains(a) {
                                            return Some(a.clone());
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    if let Some(a) = op.strip_prefix(&format!("{GEN_PREFIX}spawn_")) {
                        if self.actor_names.contains(a) {
                            return Some(a.to_owned());
                        }
                    }
                }
                None
            }
            _ => None,
        }
    }

    fn resolve_selector_actor(
        &self,
        raw_actor: &str,
        handler_name: &str,
        arg_count: usize,
        receiver: &Expr,
        env: &LowerEnv,
    ) -> Option<String> {
        if raw_actor != "__cel_infer_actor__" {
            return self.actors.contains_key(raw_actor).then(|| raw_actor.to_owned());
        }
        if let Some(a) = self.infer_receiver_actor(receiver, env) {
            return Some(a);
        }
        let mut matches = Vec::new();
        for (a_name, decl) in &self.actors {
            if decl
                .handlers
                .iter()
                .any(|h| h.name == handler_name && h.params.len() == arg_count)
            {
                matches.push(a_name.clone());
            }
        }
        (matches.len() == 1).then(|| matches.remove(0))
    }

    fn rewrite_expr(&self, expr: &Expr, env: &LowerEnv) -> Option<Expr> {
        match expr {
            Expr::Group(inner) => Some(Expr::Group(Box::new(self.rewrite_expr(inner, env)?))),
            Expr::Unary { operator, operand } if operator == "await" => {
                let inner = bare(operand);
                if let Expr::Call { callee, .. } = inner {
                    if let Some(op_name) = direct_callee(callee) {
                        if actor_operation(op_name).is_some() {
                            return self.rewrite_expr(inner, env);
                        }
                    }
                }
                Some(Expr::Unary {
                    operator: "await".into(),
                    operand: Box::new(self.rewrite_expr(operand, env)?),
                })
            }
            Expr::Variable(v) => {
                if v == "state" && env.in_actor.is_some() {
                    return Some(Expr::Variable("_cel_st".into()));
                }
                Some(Expr::Variable(v.clone()))
            }
            Expr::Call { callee, arguments } => {
                if let Some(op_name) = direct_callee(callee) {
                    if let Some(kind) = actor_operation(op_name) {
                        return self.rewrite_actor_op(kind, arguments, env);
                    }
                }
                let new_callee = Box::new(self.rewrite_expr(callee, env)?);
                let mut new_args = Vec::with_capacity(arguments.len());
                for a in arguments {
                    new_args.push(self.rewrite_expr(a, env)?);
                }
                Some(Expr::Call {
                    callee: new_callee,
                    arguments: new_args,
                })
            }
            Expr::Unary { operator, operand } if operator == "try" => {
                let rw_op = self.rewrite_expr(operand, env)?;
                if let Some(Some(ret_ty)) = &env.handler_ret {
                    if ret_ty.name == "Result" && ret_ty.arguments.len() == 2 {
                        return Some(Expr::Case {
                            scrutinee: Box::new(rw_op),
                            arms: vec![
                                MatchArm {
                                    pattern: Pattern::Variant {
                                        name: "Ok".into(),
                                        binding: Some("_cel_try_ok".into()),
                                    },
                                    body: vec![Statement::Expr(Expr::Variable("_cel_try_ok".into()))],
                                },
                                MatchArm {
                                    pattern: Pattern::Variant {
                                        name: "Err".into(),
                                        binding: Some("_cel_try_err".into()),
                                    },
                                    body: vec![Statement::Return(Some(tuple_expr(vec![
                                        Expr::Variable("_cel_st".into()),
                                        mk_call("Err", vec![Expr::Variable("_cel_try_err".into())]),
                                    ])))],
                                },
                            ],
                        });
                    } else if ret_ty.name == "Option" && ret_ty.arguments.len() == 1 {
                        return Some(Expr::Case {
                            scrutinee: Box::new(rw_op),
                            arms: vec![
                                MatchArm {
                                    pattern: Pattern::Variant {
                                        name: "Some".into(),
                                        binding: Some("_cel_try_ok".into()),
                                    },
                                    body: vec![Statement::Expr(Expr::Variable("_cel_try_ok".into()))],
                                },
                                MatchArm {
                                    pattern: Pattern::Variant {
                                        name: "None".into(),
                                        binding: None,
                                    },
                                    body: vec![Statement::Return(Some(tuple_expr(vec![
                                        Expr::Variable("_cel_st".into()),
                                        Expr::Variable("None".into()),
                                    ])))],
                                },
                            ],
                        });
                    }
                }
                Some(Expr::Unary {
                    operator: "try".into(),
                    operand: Box::new(rw_op),
                })
            }
            Expr::Unary { operator, operand } => Some(Expr::Unary {
                operator: operator.clone(),
                operand: Box::new(self.rewrite_expr(operand, env)?),
            }),
            Expr::Binary {
                operator,
                left,
                right,
            } => Some(Expr::Binary {
                operator: operator.clone(),
                left: Box::new(self.rewrite_expr(left, env)?),
                right: Box::new(self.rewrite_expr(right, env)?),
            }),
            Expr::Field { base, name } => Some(Expr::Field {
                base: Box::new(self.rewrite_expr(base, env)?),
                name: name.clone(),
            }),
            Expr::Record { name, fields } => {
                let mut out_fields = Vec::with_capacity(fields.len());
                for (fnm, fval) in fields {
                    out_fields.push((fnm.clone(), self.rewrite_expr(fval, env)?));
                }
                Some(Expr::Record {
                    name: name.clone(),
                    fields: out_fields,
                })
            }
            Expr::Array(items) => {
                let mut out = Vec::with_capacity(items.len());
                for it in items {
                    out.push(self.rewrite_expr(it, env)?);
                }
                Some(Expr::Array(out))
            }
            Expr::Typed { ty, expression } => Some(Expr::Typed {
                ty: rewrite_type(ty, &self.actor_names),
                expression: Box::new(self.rewrite_expr(expression, env)?),
            }),
            Expr::Index { base, index } => Some(Expr::Index {
                base: Box::new(self.rewrite_expr(base, env)?),
                index: Box::new(self.rewrite_expr(index, env)?),
            }),
            Expr::Slice { base, start, end } => Some(Expr::Slice {
                base: Box::new(self.rewrite_expr(base, env)?),
                start: match start {
                    Some(s) => Some(Box::new(self.rewrite_expr(s, env)?)),
                    None => None,
                },
                end: match end {
                    Some(e) => Some(Box::new(self.rewrite_expr(e, env)?)),
                    None => None,
                },
            }),
            Expr::Try(t) => Some(Expr::Try(Box::new(celc_parser::TryCatchExpr {
                body: self.rewrite_stmts(&t.body, env)?,
                of_matcher: match &t.of_matcher {
                    Some((s, e)) => Some((s.clone(), Box::new(self.rewrite_expr(e, env)?))),
                    None => None,
                },
                catch_matcher: match &t.catch_matcher {
                    Some((s, ht, e)) => Some((s.clone(), *ht, Box::new(self.rewrite_expr(e, env)?))),
                    None => None,
                },
                after_body: self.rewrite_stmts(&t.after_body, env)?,
            }))),
            Expr::Case { scrutinee, arms } => {
                let opt_actor = match bare(scrutinee) {
                    Expr::Variable(v) => env.opt_var_actors.get(v).cloned(),
                    Expr::Field { base, name }
                        if matches!(bare(base), Expr::Variable(r) if r == "state" || r == "_cel_st") =>
                    {
                        env.opt_var_actors.get(&format!("state.{name}")).cloned()
                    }
                    _ => None,
                };
                let new_scrut = Box::new(self.rewrite_expr(scrutinee, env)?);
                let mut new_arms = Vec::with_capacity(arms.len());
                for arm in arms {
                    let mut arm_env = env.clone();
                    if let (Some(a), Pattern::Variant { name, binding: Some(b) }) =
                        (&opt_actor, &arm.pattern)
                    {
                        if name == "Some" {
                            arm_env.var_actors.insert(b.clone(), a.clone());
                        }
                    }
                    new_arms.push(MatchArm {
                        pattern: arm.pattern.clone(),
                        body: self.rewrite_stmts(&arm.body, &arm_env)?,
                    });
                }
                Some(Expr::Case {
                    scrutinee: new_scrut,
                    arms: new_arms,
                })
            }
            _ => {
                if let Some(res) = celc_parser::comprehension::map_children(expr, &mut |child| {
                    self.rewrite_expr(child, env).ok_or(())
                }) {
                    return res.ok();
                }
                Some(expr.clone())
            }
        }
    }

    fn rewrite_actor_op(&self, kind: Kind, arguments: &[Expr], env: &LowerEnv) -> Option<Expr> {
        match kind {
            Kind::Spawn => {
                let [arg] = arguments else { return None };
                match bare(arg) {
                    Expr::Variable(actor_name) => {
                        let decl = self.actors.get(actor_name)?;
                        if !decl.params.is_empty() {
                            return None;
                        }
                        Some(mk_call(&format!("{GEN_PREFIX}spawn_{actor_name}"), Vec::new()))
                    }
                    Expr::Call {
                        callee,
                        arguments: ctor_args,
                    } => {
                        let Expr::Variable(actor_name) = bare(callee) else {
                            return None;
                        };
                        let decl = self.actors.get(actor_name)?;
                        if decl.params.len() != ctor_args.len() || decl.params.is_empty() {
                            return None;
                        }
                        let mut rw_args = Vec::with_capacity(ctor_args.len());
                        for a in ctor_args {
                            rw_args.push(self.rewrite_expr(a, env)?);
                        }
                        Some(mk_call(&format!("{GEN_PREFIX}spawn_{actor_name}"), rw_args))
                    }
                    _ => None,
                }
            }
            Kind::SelfRef => {
                let [arg] = arguments else { return None };
                let Expr::Variable(actor_name) = bare(arg) else {
                    return None;
                };
                if !self.actors.contains_key(actor_name) {
                    return None;
                }
                Some(mk_call(ps::PROC_SELF, Vec::new()))
            }
            Kind::Stop => {
                let [receiver, actor_expr] = arguments else {
                    return None;
                };
                let Expr::Variable(actor_name) = bare(actor_expr) else {
                    return None;
                };
                if !self.actors.contains_key(actor_name) {
                    return None;
                }
                let recv = self.rewrite_expr(receiver, env)?;
                Some(mk_call(&format!("{GEN_PREFIX}stop_{actor_name}"), vec![recv]))
            }
            Kind::Link => {
                let [receiver, actor_expr] = arguments else {
                    return None;
                };
                let Expr::Variable(actor_name) = bare(actor_expr) else {
                    return None;
                };
                if !self.actors.contains_key(actor_name) {
                    return None;
                }
                let recv = self.rewrite_expr(receiver, env)?;
                Some(mk_call(&format!("{GEN_PREFIX}link_pid"), vec![recv]))
            }
            Kind::Unlink => {
                let [receiver, actor_expr] = arguments else {
                    return None;
                };
                let Expr::Variable(actor_name) = bare(actor_expr) else {
                    return None;
                };
                if !self.actors.contains_key(actor_name) {
                    return None;
                }
                let recv = self.rewrite_expr(receiver, env)?;
                Some(mk_call(&format!("{GEN_PREFIX}unlink_pid"), vec![recv]))
            }
            Kind::CancelTimer => {
                let [timer_id] = arguments else { return None };
                let tid = self.rewrite_expr(timer_id, env)?;
                Some(mk_call(&format!("{GEN_PREFIX}cancel_timer_u64"), vec![tid]))
            }
            Kind::Call | Kind::Send => {
                let [receiver, msg] = arguments else {
                    return None;
                };
                let Expr::Call {
                    callee: msg_callee,
                    arguments: msg_args,
                } = bare(msg)
                else {
                    return None;
                };
                let Expr::Variable(selector) = bare(msg_callee) else {
                    return None;
                };
                let (raw_actor, handler_name) = selector.rsplit_once("::")?;
                let actor_name = self.resolve_selector_actor(
                    raw_actor,
                    handler_name,
                    msg_args.len(),
                    receiver,
                    env,
                )?;
                let decl = self.actors.get(&actor_name)?;
                let handler = decl.handlers.iter().find(|h| h.name == handler_name)?;
                if handler.params.len() != msg_args.len() {
                    return None;
                }
                let mut call_args = Vec::with_capacity(1 + msg_args.len());
                call_args.push(self.rewrite_expr(receiver, env)?);
                for a in msg_args {
                    call_args.push(self.rewrite_expr(a, env)?);
                }
                let prefix = if kind == Kind::Call { "call" } else { "send" };
                Some(mk_call(
                    &format!("{GEN_PREFIX}{prefix}_{actor_name}_{handler_name}"),
                    call_args,
                ))
            }
            Kind::SendAfter => {
                let [delay_ms, receiver, msg] = arguments else {
                    return None;
                };
                let Expr::Call {
                    callee: msg_callee,
                    arguments: msg_args,
                } = bare(msg)
                else {
                    return None;
                };
                let Expr::Variable(selector) = bare(msg_callee) else {
                    return None;
                };
                let (raw_actor, handler_name) = selector.rsplit_once("::")?;
                let actor_name = self.resolve_selector_actor(
                    raw_actor,
                    handler_name,
                    msg_args.len(),
                    receiver,
                    env,
                )?;
                let decl = self.actors.get(&actor_name)?;
                let handler = decl.handlers.iter().find(|h| h.name == handler_name)?;
                if handler.params.len() != msg_args.len() {
                    return None;
                }
                let mut call_args = Vec::with_capacity(2 + msg_args.len());
                call_args.push(self.rewrite_expr(delay_ms, env)?);
                call_args.push(self.rewrite_expr(receiver, env)?);
                for a in msg_args {
                    call_args.push(self.rewrite_expr(a, env)?);
                }
                Some(mk_call(
                    &format!("{GEN_PREFIX}send_after_{actor_name}_{handler_name}"),
                    call_args,
                ))
            }
            _ => None,
        }
    }

    /// Rewrites a statement block. When `handler_ret` is `Some(opt_reply_ty)`, `return` statements
    /// inside an Actor handler are rewritten to `return {_cel_st, val};` (or `return {_cel_st, true};`).
    fn rewrite_stmts(
        &self,
        stmts: &[Statement],
        env: &LowerEnv,
    ) -> Option<Vec<Statement>> {
        let mut cur = env.clone();
        let mut out = Vec::with_capacity(stmts.len() + 1);
        for st in stmts {
            match st {
                Statement::Let { name, ty, value } => {
                    let inferred = ty
                        .as_ref()
                        .and_then(|t| self.actor_from_type(t))
                        .or_else(|| self.infer_receiver_actor(value, &cur));
                    let opt_inferred = ty.as_ref().and_then(|t| {
                        (t.name == "Option" && t.arguments.len() == 1)
                            .then(|| self.actor_from_type(&t.arguments[0]))
                            .flatten()
                    });
                    let rw_ty = ty.as_ref().map(|t| rewrite_type(t, &self.actor_names));
                    let rw_val = self.rewrite_expr(value, &cur)?;
                    if let Some(a) = inferred {
                        cur.var_actors.insert(name.clone(), a);
                    }
                    if let Some(a) = opt_inferred {
                        cur.opt_var_actors.insert(name.clone(), a);
                    }
                    out.push(Statement::Let {
                        name: name.clone(),
                        ty: rw_ty,
                        value: rw_val,
                    });
                }
                Statement::Expr(e) => {
                    let rw_e = self.rewrite_expr(e, &cur)?;
                    if let Expr::Case { scrutinee, arms } = rw_e {
                        if !arms.is_empty() && arms.iter().all(|a| stmt_list_always_returns(&a.body)) {
                            out.push(Statement::Match {
                                scrutinee: *scrutinee,
                                arms,
                            });
                            continue;
                        }
                        out.push(Statement::Expr(Expr::Case { scrutinee, arms }));
                    } else {
                        out.push(Statement::Expr(rw_e));
                    }
                }
                Statement::Return(val_opt) => {
                    if let Some(h_ret) = &cur.handler_ret {
                        match (h_ret, val_opt) {
                            (Some(ret_ty), Some(e)) => {
                                let rw = self.rewrite_expr(e, &cur)?;
                                out.push(Statement::Let {
                                    name: "_cel_hret".into(),
                                    ty: Some(ret_ty.clone()),
                                    value: rw,
                                });
                                out.push(Statement::Return(Some(tuple_expr(vec![
                                    Expr::Variable("_cel_st".into()),
                                    Expr::Variable("_cel_hret".into()),
                                ]))));
                            }
                            (None, None) => {
                                out.push(Statement::Return(Some(tuple_expr(vec![
                                    Expr::Variable("_cel_st".into()),
                                    Expr::Boolean(true),
                                ]))));
                            }
                            _ => return None,
                        }
                    } else {
                        let rw = match val_opt {
                            Some(e) => Some(self.rewrite_expr(e, &cur)?),
                            None => None,
                        };
                        out.push(Statement::Return(rw));
                    }
                }
                Statement::Block(b) => {
                    out.push(Statement::Block(self.rewrite_stmts(b, &cur)?));
                }
                Statement::If {
                    condition,
                    then_body,
                    else_body,
                } => {
                    out.push(Statement::If {
                        condition: self.rewrite_expr(condition, &cur)?,
                        then_body: self.rewrite_stmts(then_body, &cur)?,
                        else_body: self.rewrite_stmts(else_body, &cur)?,
                    });
                }
                Statement::While { condition, body } => {
                    out.push(Statement::While {
                        condition: self.rewrite_expr(condition, &cur)?,
                        body: self.rewrite_stmts(body, &cur)?,
                    });
                }
                Statement::For {
                    name,
                    iterable,
                    body,
                } => {
                    out.push(Statement::For {
                        name: name.clone(),
                        iterable: self.rewrite_expr(iterable, &cur)?,
                        body: self.rewrite_stmts(body, &cur)?,
                    });
                }
                Statement::Match { scrutinee, arms } => {
                    let rw_scrut = self.rewrite_expr(scrutinee, &cur)?;
                    let mut rw_arms = Vec::with_capacity(arms.len());
                    let opt_actor = match bare(scrutinee) {
                        Expr::Variable(v) => cur.opt_var_actors.get(v).cloned(),
                        Expr::Field { base, name }
                            if matches!(bare(base), Expr::Variable(r) if r == "state" || r == "_cel_st") =>
                        {
                            cur.opt_var_actors.get(&format!("state.{name}")).cloned()
                        }
                        _ => None,
                    };
                    for arm in arms {
                        let mut arm_env = cur.clone();
                        if let (Some(a), Pattern::Variant { name, binding: Some(b) }) =
                            (&opt_actor, &arm.pattern)
                        {
                            if name == "Some" {
                                arm_env.var_actors.insert(b.clone(), a.clone());
                            }
                        }
                        rw_arms.push(MatchArm {
                            pattern: arm.pattern.clone(),
                            body: self.rewrite_stmts(&arm.body, &arm_env)?,
                        });
                    }
                    out.push(Statement::Match {
                        scrutinee: rw_scrut,
                        arms: rw_arms,
                    });
                }
                Statement::Break | Statement::Continue => out.push(st.clone()),
            }
        }
        Some(out)
    }
}

/// Attempt to lower all `actor Name` declarations in `program` onto `cel-proc` monomorphized
/// `gen_server` state machines. Returns `None` when `program` has no `Item::Actor` or relies on
/// `ScheduledActor`-only capabilities.
pub fn try_lower_actors_to_proc(program: &Program) -> Option<Program> {
    let actors: BTreeMap<String, Actor> = program
        .items
        .iter()
        .filter_map(|it| match it {
            Item::Actor(a) => Some((a.name.clone(), a.clone())),
            _ => None,
        })
        .collect();
    if !is_eligible(program, &actors) {
        return None;
    }

    let actor_names: BTreeSet<String> = actors.keys().cloned().collect();
    let ctx = ActorLowerCtx {
        actors,
        actor_names: actor_names.clone(),
    };

    let mut out_prog = program.clone();
    out_prog.items.clear();

    // 1. Rewrite `ActorRef<A>` -> `Pid` across user struct/enum/impl declarations.
    for td in &mut out_prog.types {
        match td {
            TypeDecl::Struct(s) => {
                for f in &mut s.fields {
                    f.ty = rewrite_type(&f.ty, &actor_names);
                }
            }
            TypeDecl::Enum(e) => {
                for v in &mut e.variants {
                    if let Some(p) = &mut v.payload {
                        *p = rewrite_type(p, &actor_names);
                    }
                }
            }
        }
    }
    for imp in &mut out_prog.impls {
        imp.for_type = rewrite_type(&imp.for_type, &actor_names);
        for assoc in &mut imp.associated_types {
            assoc.ty = rewrite_type(&assoc.ty, &actor_names);
        }
        for m in &mut imp.methods {
            let mut env = LowerEnv::default();
            for p in &mut m.params {
                if let Some(a) = ctx.actor_from_type(&p.ty) {
                    env.var_actors.insert(p.name.clone(), a);
                }
                p.ty = rewrite_type(&p.ty, &actor_names);
            }
            if let Some(ret) = &mut m.output {
                *ret = rewrite_type(ret, &actor_names);
            }
            m.body = ctx.rewrite_stmts(&m.body, &env)?;
        }
    }

    // 2. Inject shared `_CelActorFromAny`, `_CelActorCallError`, and common Pid/Timer helpers.

    out_prog.types.push(TypeDecl::Struct(StructDecl {
        name: FROM_ANY_TYPE.into(),
        type_params: Vec::new(),
        type_bounds: Vec::new(),
        where_clause: Vec::new(),
        public: false,
        fields: vec![
            Parameter {
                name: "caller".into(),
                ty: plain(ps::PROC_PID_TYPE),
            },
            Parameter {
                name: "reply_token".into(),
                ty: plain("u64"),
            },
        ],
    }));

    out_prog.items.push(Item::Function(Function {
        name: format!("{GEN_PREFIX}link_pid"),
        type_params: Vec::new(),
        type_bounds: Vec::new(),
        where_clause: Vec::new(),
        is_async: false,
        public: false,
        message_id: None,
        params: vec![Parameter {
            name: "target".into(),
            ty: plain(ps::PROC_PID_TYPE),
        }],
        output: None,
        body: vec![Statement::Let {
            name: "_ok".into(),
            ty: Some(plain("bool")),
            value: mk_call(ps::PROC_LINK, vec![Expr::Variable("target".into())]),
        }],
    }));

    out_prog.items.push(Item::Function(Function {
        name: format!("{GEN_PREFIX}unlink_pid"),
        type_params: Vec::new(),
        type_bounds: Vec::new(),
        where_clause: Vec::new(),
        is_async: false,
        public: false,
        message_id: None,
        params: vec![Parameter {
            name: "target".into(),
            ty: plain(ps::PROC_PID_TYPE),
        }],
        output: Some(plain("bool")),
        body: vec![
            Statement::Expr(mk_call(
                ps::PROC_UNLINK,
                vec![Expr::Variable("target".into())],
            )),
            Statement::Return(Some(Expr::Boolean(true))),
        ],
    }));

    out_prog.items.push(Item::Function(Function {
        name: format!("{GEN_PREFIX}cancel_timer_u64"),
        type_params: Vec::new(),
        type_bounds: Vec::new(),
        where_clause: Vec::new(),
        is_async: false,
        public: false,
        message_id: None,
        params: vec![Parameter {
            name: "raw_id".into(),
            ty: plain("u64"),
        }],
        output: Some(plain("bool")),
        body: vec![
            Statement::Let {
                name: "_tref".into(),
                ty: Some(plain(ps::PROC_TIMER_REF_TYPE)),
                value: Expr::Record {
                    name: ps::PROC_TIMER_REF_TYPE.into(),
                    fields: vec![("__cel_proc_raw".into(), Expr::Variable("raw_id".into()))],
                },
            },
            Statement::Return(Some(mk_call(
                ps::PROC_CANCEL_TIMER,
                vec![Expr::Variable("_tref".into())],
            ))),
        ],
    }));

    // 3. Rewrite existing user functions.
    for item in &program.items {
        if let Item::Function(f) = item {
            let mut nf = f.clone();
            let mut env = LowerEnv::default();
            for p in &mut nf.params {
                if let Some(a) = ctx.actor_from_type(&p.ty) {
                    env.var_actors.insert(p.name.clone(), a);
                }
                p.ty = rewrite_type(&p.ty, &actor_names);
            }
            if let Some(ret) = &mut nf.output {
                *ret = rewrite_type(ret, &actor_names);
            }
            nf.body = ctx.rewrite_stmts(&nf.body, &env)?;
            out_prog.items.push(Item::Function(nf));
        }
    }

    // 4. Synthesize monomorphized `gen_server` types, handlers, loop, and client wrappers per `Actor`.
    for actor in ctx.actors.values() {
        let a_name = &actor.name;
        let state_ty_name = format!("{TYPE_PREFIX}State_{a_name}");
        let call_ty_name = format!("{TYPE_PREFIX}Call_{a_name}");
        let cast_ty_name = format!("{TYPE_PREFIX}Cast_{a_name}");
        let state_ty = plain(&state_ty_name);
        let call_ty = plain(&call_ty_name);
        let cast_ty = plain(&cast_ty_name);

        // State struct
        let mut state_env = LowerEnv {
            var_actors: HashMap::new(),
            opt_var_actors: HashMap::new(),
            in_actor: Some(a_name.clone()),
            handler_ret: None,
        };
        let state_fields: Vec<Parameter> = if actor.state.is_empty() {
            vec![Parameter {
                name: "_empty".into(),
                ty: plain("u64"),
            }]
        } else {
            let mut fields = Vec::with_capacity(actor.state.len());
            for sf in &actor.state {
                if let Some(target_a) = ctx.actor_from_type(&sf.ty) {
                    state_env
                        .var_actors
                        .insert(format!("state.{}", sf.name), target_a);
                } else if sf.ty.name == "Option" && sf.ty.arguments.len() == 1 {
                    if let Some(target_a) = ctx.actor_from_type(&sf.ty.arguments[0]) {
                        state_env
                            .opt_var_actors
                            .insert(format!("state.{}", sf.name), target_a);
                    }
                }
                fields.push(Parameter {
                    name: sf.name.clone(),
                    ty: rewrite_type(&sf.ty, &actor_names),
                });
            }
            fields
        };
        out_prog.types.push(TypeDecl::Struct(StructDecl {
            name: state_ty_name.clone(),
            type_params: Vec::new(),
            type_bounds: Vec::new(),
            where_clause: Vec::new(),
            public: false,
            fields: state_fields,
        }));

        let mut call_variants = Vec::with_capacity(actor.handlers.len() + 1);
        let mut cast_variants = Vec::with_capacity(actor.handlers.len().max(1));
        let mut call_match_arms = Vec::with_capacity(actor.handlers.len() + 1);
        let mut cast_match_arms = Vec::with_capacity(actor.handlers.len() + 1);

        for h in &actor.handlers {
            let h_name = &h.name;
            let rw_params: Vec<Parameter> = h
                .params
                .iter()
                .map(|p| Parameter {
                    name: p.name.clone(),
                    ty: rewrite_type(&p.ty, &actor_names),
                })
                .collect();
            let rw_output = h.output.as_ref().map(|t| rewrite_type(t, &actor_names));
            let wire_reply_ty = rw_output.clone().unwrap_or_else(|| plain("bool"));

            let payload_ty = if rw_params.is_empty() {
                None
            } else {
                let args_struct_name = format!("{TYPE_PREFIX}Args_{a_name}_{h_name}");
                out_prog.types.push(TypeDecl::Struct(StructDecl {
                    name: args_struct_name.clone(),
                    type_params: Vec::new(),
                    type_bounds: Vec::new(),
                    where_clause: Vec::new(),
                    public: false,
                    fields: rw_params.clone(),
                }));
                Some(plain(&args_struct_name))
            };

            call_variants.push(EnumVariant {
                name: h_name.clone(),
                payload: payload_ty.clone(),
            });
            cast_variants.push(EnumVariant {
                name: h_name.clone(),
                payload: payload_ty.clone(),
            });

            // Reply witness `__cel_gs_reply_meta___CelActorCall_<A>__<H>`
            out_prog.items.push(Item::Function(Function {
                name: format!("{}{call_ty_name}__{h_name}", ps::GS_REPLY_META_PREFIX),
                type_params: Vec::new(),
                type_bounds: Vec::new(),
                where_clause: Vec::new(),
                is_async: false,
                public: false,
                message_id: None,
                params: vec![
                    Parameter {
                        name: "_e".into(),
                        ty: call_ty.clone(),
                    },
                    Parameter {
                        name: h_name.clone(),
                        ty: wire_reply_ty.clone(),
                    },
                ],
                output: None,
                body: Vec::new(),
            }));

            // Handler implementation `_cel_actor_impl_<A>_<H>(_st_in, params...) -> {State, ReplyTy}`
            let impl_fn_name = format!("{GEN_PREFIX}impl_{a_name}_{h_name}");
            let mut h_env = state_env.clone();
            h_env.handler_ret = Some(rw_output.clone());
            for p in &h.params {
                if let Some(ta) = ctx.actor_from_type(&p.ty) {
                    h_env.var_actors.insert(p.name.clone(), ta);
                } else if p.ty.name == "Option" && p.ty.arguments.len() == 1 {
                    if let Some(ta) = ctx.actor_from_type(&p.ty.arguments[0]) {
                        h_env.opt_var_actors.insert(p.name.clone(), ta);
                    }
                }
            }
            let mut impl_body = Vec::with_capacity(h.body.len() + 3);
            impl_body.push(Statement::Let {
                name: "_cel_st".into(),
                ty: Some(state_ty.clone()),
                value: Expr::Variable("_st_in".into()),
            });
            let mut rw_h_stmts = ctx.rewrite_stmts(&h.body, &h_env)?;
            if let Some(ret_ty) = &rw_output {
                if !stmt_list_always_returns(&rw_h_stmts) {
                    if let Some(Statement::Expr(_)) = rw_h_stmts.last() {
                        if let Some(Statement::Expr(tail_e)) = rw_h_stmts.pop() {
                            rw_h_stmts.push(Statement::Let {
                                name: "_cel_htail".into(),
                                ty: Some(ret_ty.clone()),
                                value: tail_e,
                            });
                            rw_h_stmts.push(Statement::Return(Some(tuple_expr(vec![
                                Expr::Variable("_cel_st".into()),
                                Expr::Variable("_cel_htail".into()),
                            ]))));
                        }
                    }
                }
            }
            impl_body.extend(rw_h_stmts);
            if rw_output.is_none() && !stmt_list_always_returns(&impl_body) {
                impl_body.push(Statement::Return(Some(tuple_expr(vec![
                    Expr::Variable("_cel_st".into()),
                    Expr::Boolean(true),
                ]))));
            }
            let mut impl_params = Vec::with_capacity(1 + rw_params.len());
            impl_params.push(Parameter {
                name: "_st_in".into(),
                ty: state_ty.clone(),
            });
            impl_params.extend(rw_params.clone());
            let pair_ret_ty = tuple_ty(vec![state_ty.clone(), wire_reply_ty.clone()]);
            out_prog.items.push(Item::Function(Function {
                name: impl_fn_name.clone(),
                type_params: Vec::new(),
                type_bounds: Vec::new(),
                where_clause: Vec::new(),
                is_async: false,
                public: false,
                message_id: None,
                params: impl_params,
                output: Some(pair_ret_ty.clone()),
                body: impl_body,
            }));

            // Build `Call` & `Cast` match arms inside `_cel_actor_gs_loop_<A>`
            let unpack_call_args: Vec<Expr> = if payload_ty.is_some() {
                let mut v = vec![Expr::Variable("_cel_st".into())];
                for p in &rw_params {
                    v.push(Expr::Field {
                        base: Box::new(Expr::Variable("_cel_pl".into())),
                        name: p.name.clone(),
                    });
                }
                v
            } else {
                vec![Expr::Variable("_cel_st".into())]
            };

            call_match_arms.push(MatchArm {
                pattern: Pattern::Variant {
                    name: format!("{call_ty_name}::{h_name}"),
                    binding: payload_ty.as_ref().map(|_| "_cel_pl".into()),
                },
                body: vec![
                    Statement::Let {
                        name: "_cel_out".into(),
                        ty: Some(pair_ret_ty.clone()),
                        value: mk_call(&impl_fn_name, unpack_call_args.clone()),
                    },
                    Statement::Expr(Expr::Binary {
                        operator: "=".into(),
                        left: Box::new(Expr::Variable("_cel_st".into())),
                        right: Box::new(Expr::Field {
                            base: Box::new(Expr::Variable("_cel_out".into())),
                            name: tuple_field(2, 0),
                        }),
                    }),
                    Statement::Expr(mk_call(
                        ps::PROC_GS_STAGE_REPLY,
                        vec![Expr::Field {
                            base: Box::new(Expr::Variable("_cel_out".into())),
                            name: tuple_field(2, 1),
                        }],
                    )),
                    Statement::Expr(mk_call(ps::PROC_GS_COMMIT_REPLY, Vec::new())),
                ],
            });

            cast_match_arms.push(MatchArm {
                pattern: Pattern::Variant {
                    name: format!("{cast_ty_name}::{h_name}"),
                    binding: payload_ty.as_ref().map(|_| "_cel_pl".into()),
                },
                body: vec![
                    Statement::Let {
                        name: "_cel_out".into(),
                        ty: Some(pair_ret_ty.clone()),
                        value: mk_call(&impl_fn_name, unpack_call_args),
                    },
                    Statement::Expr(Expr::Binary {
                        operator: "=".into(),
                        left: Box::new(Expr::Variable("_cel_st".into())),
                        right: Box::new(Expr::Field {
                            base: Box::new(Expr::Variable("_cel_out".into())),
                            name: tuple_field(2, 0),
                        }),
                    }),
                ],
            });

            // Client wrappers: `_cel_actor_call_<A>_<H>`, `_cel_actor_send_<A>_<H>`, `_cel_actor_send_after_<A>_<H>`
            let build_variant = |enum_name: &str| -> Expr {
                let vqual = format!("{enum_name}::{h_name}");
                if let Some(pty) = &payload_ty {
                    mk_call(
                        &vqual,
                        vec![Expr::Record {
                            name: pty.name.clone(),
                            fields: rw_params
                                .iter()
                                .map(|p| (p.name.clone(), Expr::Variable(p.name.clone())))
                                .collect(),
                        }],
                    )
                } else {
                    Expr::Variable(vqual)
                }
            };

            let mut client_params = Vec::with_capacity(1 + rw_params.len());
            client_params.push(Parameter {
                name: "_target".into(),
                ty: plain(ps::PROC_PID_TYPE),
            });
            client_params.extend(rw_params.clone());

            let call_res_ty = Type {
                name: "Result".into(),
                arguments: vec![wire_reply_ty.clone(), plain("__cel_proc_CallError")],
            };
            let ok_arm_body = if rw_output.is_some() {
                vec![Statement::Return(Some(Expr::Variable("_val".into())))]
            } else {
                vec![Statement::Return(None)]
            };
            let mut err_arm_body = vec![Statement::Expr(mk_call(
                ps::PROC_EXIT_SELF,
                vec![mk_call(
                    &format!("{PROC_EXIT_REASON_TYPE}::Custom"),
                    vec![Expr::Atom("actor_call_failed".into())],
                )],
            ))];
            if let Some(ret_ty) = &rw_output {
                let dummy = synth_dummy_expr(ret_ty, &out_prog.types, 0)?;
                err_arm_body.push(Statement::Return(Some(dummy)));
            } else {
                err_arm_body.push(Statement::Return(None));
            }
            out_prog.items.push(Item::Function(Function {
                name: format!("{GEN_PREFIX}call_{a_name}_{h_name}"),
                type_params: Vec::new(),
                type_bounds: Vec::new(),
                where_clause: Vec::new(),
                is_async: false,
                public: false,
                message_id: None,
                params: client_params.clone(),
                output: rw_output.clone(),
                body: vec![
                    Statement::Let {
                        name: "_res".into(),
                        ty: Some(call_res_ty),
                        value: mk_call(
                            ps::PROC_GS_CALL,
                            vec![
                                Expr::Variable("_target".into()),
                                build_variant(&call_ty_name),
                                Expr::UnsignedInteger(u64::MAX),
                            ],
                        ),
                    },
                    Statement::Match {
                        scrutinee: Expr::Variable("_res".into()),
                        arms: vec![
                            MatchArm {
                                pattern: Pattern::Variant {
                                    name: "Ok".into(),
                                    binding: Some("_val".into()),
                                },
                                body: ok_arm_body,
                            },
                            MatchArm {
                                pattern: Pattern::Wildcard,
                                body: err_arm_body,
                            },
                        ],
                    },
                ],
            }));

            out_prog.items.push(Item::Function(Function {
                name: format!("{GEN_PREFIX}send_{a_name}_{h_name}"),
                type_params: Vec::new(),
                type_bounds: Vec::new(),
                where_clause: Vec::new(),
                is_async: false,
                public: false,
                message_id: None,
                params: client_params,
                output: None,
                body: vec![Statement::Expr(mk_call(
                    ps::PROC_GS_CAST,
                    vec![Expr::Variable("_target".into()), build_variant(&cast_ty_name)],
                ))],
            }));

            let mut sa_params = Vec::with_capacity(2 + rw_params.len());
            sa_params.push(Parameter {
                name: "_delay_ms".into(),
                ty: plain("u64"),
            });
            sa_params.push(Parameter {
                name: "_target".into(),
                ty: plain(ps::PROC_PID_TYPE),
            });
            sa_params.extend(rw_params.clone());
            out_prog.items.push(Item::Function(Function {
                name: format!("{GEN_PREFIX}send_after_{a_name}_{h_name}"),
                type_params: Vec::new(),
                type_bounds: Vec::new(),
                where_clause: Vec::new(),
                is_async: false,
                public: false,
                message_id: None,
                params: sa_params,
                output: Some(plain("u64")),
                body: vec![
                    Statement::Let {
                        name: "_tref".into(),
                        ty: Some(plain(ps::PROC_TIMER_REF_TYPE)),
                        value: mk_call(
                            ps::PROC_SEND_AFTER,
                            vec![
                                Expr::Variable("_delay_ms".into()),
                                Expr::Variable("_target".into()),
                                build_variant(&cast_ty_name),
                            ],
                        ),
                    },
                    Statement::Return(Some(Expr::Field {
                        base: Box::new(Expr::Variable("_tref".into())),
                        name: "__cel_proc_raw".into(),
                    })),
                ],
            }));
        }

        // Add `__GsStopSync` variant & witness to `_CelActorCall_<A>`
        call_variants.push(EnumVariant {
            name: "__GsStopSync".into(),
            payload: None,
        });
        out_prog.items.push(Item::Function(Function {
            name: format!("{}{call_ty_name}____GsStopSync", ps::GS_REPLY_META_PREFIX),
            type_params: Vec::new(),
            type_bounds: Vec::new(),
            where_clause: Vec::new(),
            is_async: false,
            public: false,
            message_id: None,
            params: vec![
                Parameter {
                    name: "_e".into(),
                    ty: call_ty.clone(),
                },
                Parameter {
                    name: "__GsStopSync".into(),
                    ty: plain("bool"),
                },
            ],
            output: None,
            body: Vec::new(),
        }));
        call_match_arms.push(MatchArm {
            pattern: Pattern::Variant {
                name: format!("{call_ty_name}::__GsStopSync"),
                binding: None,
            },
            body: vec![Statement::Expr(mk_call(
                ps::PROC_EXIT_SELF,
                vec![Expr::Variable(format!("{PROC_EXIT_REASON_TYPE}::Normal"))],
            ))],
        });

        if cast_variants.is_empty() {
            cast_variants.push(EnumVariant {
                name: "_Noop".into(),
                payload: None,
            });
            cast_match_arms.push(MatchArm {
                pattern: Pattern::Wildcard,
                body: Vec::new(),
            });
        }

        out_prog.types.push(TypeDecl::Enum(EnumDecl {
            name: call_ty_name.clone(),
            type_params: Vec::new(),
            type_bounds: Vec::new(),
            where_clause: Vec::new(),
            public: false,
            variants: call_variants,
        }));
        out_prog.types.push(TypeDecl::Enum(EnumDecl {
            name: cast_ty_name.clone(),
            type_params: Vec::new(),
            type_bounds: Vec::new(),
            where_clause: Vec::new(),
            public: false,
            variants: cast_variants,
        }));

        // Server loop `_cel_actor_gs_loop_<A>(_st0: State)`
        let loop_fn_name = format!("{GEN_PREFIX}gs_loop_{a_name}");
        let call_pair_ty = tuple_ty(vec![call_ty.clone(), plain(FROM_ANY_TYPE)]);
        let exit_pair_ty = tuple_ty(vec![
            plain(ps::PROC_PID_TYPE),
            plain(PROC_EXIT_REASON_TYPE),
        ]);
        let down_triple_ty = tuple_ty(vec![
            plain(ps::PROC_MONITOR_REF_TYPE),
            plain(ps::PROC_PID_TYPE),
            plain(PROC_EXIT_REASON_TYPE),
        ]);

        let loop_ev_arms = vec![
            MatchArm {
                pattern: Pattern::UnsignedInteger(0),
                body: vec![
                    Statement::Let {
                        name: "_cel_pair".into(),
                        ty: Some(call_pair_ty),
                        value: mk_call(ps::PROC_GS_TAKE_CALL, Vec::new()),
                    },
                    Statement::Let {
                        name: "_cel_req".into(),
                        ty: Some(call_ty.clone()),
                        value: Expr::Field {
                            base: Box::new(Expr::Variable("_cel_pair".into())),
                            name: tuple_field(2, 0),
                        },
                    },
                    Statement::Match {
                        scrutinee: Expr::Variable("_cel_req".into()),
                        arms: call_match_arms,
                    },
                ],
            },
            MatchArm {
                pattern: Pattern::UnsignedInteger(1),
                body: vec![
                    Statement::Let {
                        name: "_cel_cmsg".into(),
                        ty: Some(cast_ty.clone()),
                        value: mk_call(ps::PROC_GS_TAKE_CAST, Vec::new()),
                    },
                    Statement::Match {
                        scrutinee: Expr::Variable("_cel_cmsg".into()),
                        arms: cast_match_arms.clone(),
                    },
                ],
            },
            MatchArm {
                pattern: Pattern::UnsignedInteger(2),
                body: Vec::new(),
            },
            MatchArm {
                pattern: Pattern::UnsignedInteger(3),
                body: vec![Statement::Let {
                    name: "_cel_ex".into(),
                    ty: Some(exit_pair_ty),
                    value: mk_call(ps::PROC_GS_TAKE_EXIT, Vec::new()),
                }],
            },
            MatchArm {
                pattern: Pattern::UnsignedInteger(4),
                body: vec![Statement::Let {
                    name: "_cel_dn".into(),
                    ty: Some(down_triple_ty),
                    value: mk_call(ps::PROC_GS_TAKE_DOWN, Vec::new()),
                }],
            },
            MatchArm {
                pattern: Pattern::Wildcard,
                body: vec![
                    Statement::Let {
                        name: "_cel_imsg".into(),
                        ty: Some(cast_ty.clone()),
                        value: mk_call(ps::PROC_GS_TAKE_INFO_TYPED, Vec::new()),
                    },
                    Statement::Match {
                        scrutinee: Expr::Variable("_cel_imsg".into()),
                        arms: cast_match_arms,
                    },
                ],
            },
        ];

        out_prog.items.push(Item::Function(Function {
            name: loop_fn_name.clone(),
            type_params: Vec::new(),
            type_bounds: Vec::new(),
            where_clause: Vec::new(),
            is_async: false,
            public: false,
            message_id: None,
            params: vec![Parameter {
                name: "_st0".into(),
                ty: state_ty.clone(),
            }],
            output: None,
            body: vec![
                Statement::Let {
                    name: "_cel_st".into(),
                    ty: Some(state_ty.clone()),
                    value: Expr::Variable("_st0".into()),
                },
                Statement::Let {
                    name: "_cel_run".into(),
                    ty: Some(plain("bool")),
                    value: Expr::Boolean(true),
                },
                Statement::While {
                    condition: Expr::Variable("_cel_run".into()),
                    body: vec![
                        Statement::Let {
                            name: "_cel_ev".into(),
                            ty: Some(plain("u64")),
                            value: mk_call(
                                ps::PROC_GS_WAIT_EVENT,
                                vec![Expr::UnsignedInteger(u64::MAX)],
                            ),
                        },
                        Statement::Match {
                            scrutinee: Expr::Variable("_cel_ev".into()),
                            arms: loop_ev_arms,
                        },
                    ],
                },
            ],
        }));

        // Entry `_cel_actor_gs_entry_<A>(actor.params...)`
        let entry_fn_name = format!("{GEN_PREFIX}gs_entry_{a_name}");
        let rw_ctor_params: Vec<Parameter> = actor
            .params
            .iter()
            .map(|p| Parameter {
                name: p.name.clone(),
                ty: rewrite_type(&p.ty, &actor_names),
            })
            .collect();
        let mut init_env = LowerEnv::default();
        for p in &actor.params {
            if let Some(ta) = ctx.actor_from_type(&p.ty) {
                init_env.var_actors.insert(p.name.clone(), ta);
            }
        }
        let mut entry_body = Vec::with_capacity(actor.state.len() + 3);
        let state_record = if actor.state.is_empty() {
            Expr::Record {
                name: state_ty_name.clone(),
                fields: vec![("_empty".into(), Expr::UnsignedInteger(0))],
            }
        } else {
            let mut rec_fields = Vec::with_capacity(actor.state.len());
            for (idx, sf) in actor.state.iter().enumerate() {
                let tmp = format!("_init_f_{idx}");
                let rw_ft = rewrite_type(&sf.ty, &actor_names);
                let rw_init = ctx.rewrite_expr(&sf.initial, &init_env)?;
                entry_body.push(Statement::Let {
                    name: tmp.clone(),
                    ty: Some(rw_ft),
                    value: rw_init,
                });
                rec_fields.push((sf.name.clone(), Expr::Variable(tmp)));
            }
            Expr::Record {
                name: state_ty_name.clone(),
                fields: rec_fields,
            }
        };
        entry_body.push(Statement::Let {
            name: "_st0".into(),
            ty: Some(state_ty.clone()),
            value: state_record,
        });
        entry_body.push(Statement::Expr(mk_call(ps::PROC_GS_INIT_ACK_OK, Vec::new())));
        entry_body.push(Statement::Expr(mk_call(
            &loop_fn_name,
            vec![Expr::Variable("_st0".into())],
        )));

        out_prog.items.push(Item::Function(Function {
            name: entry_fn_name.clone(),
            type_params: Vec::new(),
            type_bounds: Vec::new(),
            where_clause: Vec::new(),
            is_async: false,
            public: false,
            message_id: None,
            params: rw_ctor_params.clone(),
            output: None,
            body: entry_body,
        }));

        // Spawn wrapper `_cel_actor_spawn_<A>(actor.params...) -> Pid`
        let mut fn_ref_args = Vec::with_capacity(1 + rw_ctor_params.len());
        fn_ref_args.push(Expr::Variable(entry_fn_name));
        for p in &rw_ctor_params {
            fn_ref_args.push(Expr::Variable(p.name.clone()));
        }
        let start_res_ty = Type {
            name: "Result".into(),
            arguments: vec![plain(ps::PROC_PID_TYPE), plain(PROC_EXIT_REASON_TYPE)],
        };
        out_prog.items.push(Item::Function(Function {
            name: format!("{GEN_PREFIX}spawn_{a_name}"),
            type_params: Vec::new(),
            type_bounds: Vec::new(),
            where_clause: Vec::new(),
            is_async: false,
            public: false,
            message_id: None,
            params: rw_ctor_params,
            output: Some(plain(ps::PROC_PID_TYPE)),
            body: vec![
                Statement::Let {
                    name: "_sres".into(),
                    ty: Some(start_res_ty),
                    value: mk_call(
                        ps::PROC_GS_START,
                        vec![Expr::UnsignedInteger(0), mk_call("fn_ref", fn_ref_args)],
                    ),
                },
                Statement::Match {
                    scrutinee: Expr::Variable("_sres".into()),
                    arms: vec![
                        MatchArm {
                            pattern: Pattern::Variant {
                                name: "Ok".into(),
                                binding: Some("_pid".into()),
                            },
                            body: vec![Statement::Return(Some(Expr::Variable("_pid".into())))],
                        },
                        MatchArm {
                            pattern: Pattern::Wildcard,
                            body: vec![
                                Statement::Expr(mk_call(
                                    ps::PROC_EXIT_SELF,
                                    vec![mk_call(
                                        &format!("{PROC_EXIT_REASON_TYPE}::Custom"),
                                        vec![Expr::Atom("actor_spawn_failed".into())],
                                    )],
                                )),
                                Statement::Return(Some(Expr::Record {
                                    name: ps::PROC_PID_TYPE.into(),
                                    fields: vec![(
                                        "__cel_proc_raw".into(),
                                        Expr::UnsignedInteger(0),
                                    )],
                                })),
                            ],
                        },
                    ],
                },
            ],
        }));

        // Stop wrapper `_cel_actor_stop_<A>(_target: Pid)`
        let stop_res_ty = Type {
            name: "Result".into(),
            arguments: vec![plain("bool"), plain("__cel_proc_CallError")],
        };
        out_prog.items.push(Item::Function(Function {
            name: format!("{GEN_PREFIX}stop_{a_name}"),
            type_params: Vec::new(),
            type_bounds: Vec::new(),
            where_clause: Vec::new(),
            is_async: false,
            public: false,
            message_id: None,
            params: vec![Parameter {
                name: "_target".into(),
                ty: plain(ps::PROC_PID_TYPE),
            }],
            output: None,
            body: vec![
                Statement::If {
                    condition: Expr::Binary {
                        operator: "==".into(),
                        left: Box::new(Expr::Field {
                            base: Box::new(Expr::Variable("_target".into())),
                            name: "__cel_proc_raw".into(),
                        }),
                        right: Box::new(Expr::Field {
                            base: Box::new(mk_call(ps::PROC_SELF, Vec::new())),
                            name: "__cel_proc_raw".into(),
                        }),
                    },
                    then_body: vec![Statement::Expr(mk_call(
                        ps::PROC_EXIT_SELF,
                        vec![Expr::Variable(format!("{PROC_EXIT_REASON_TYPE}::Normal"))],
                    ))],
                    else_body: vec![
                        Statement::Let {
                            name: "_srep".into(),
                            ty: Some(stop_res_ty),
                            value: mk_call(
                                ps::PROC_GS_CALL,
                                vec![
                                    Expr::Variable("_target".into()),
                                    Expr::Variable(format!("{call_ty_name}::__GsStopSync")),
                                    Expr::UnsignedInteger(u64::MAX),
                                ],
                            ),
                        },
                        Statement::While {
                            condition: mk_call(
                                ps::PROC_IS_ALIVE,
                                vec![Expr::Variable("_target".into())],
                            ),
                            body: vec![Statement::Let {
                                name: "_w".into(),
                                ty: Some(plain("u64")),
                                value: mk_call(
                                    ps::PROC_RECV_WAIT,
                                    vec![Expr::UnsignedInteger(1)],
                                ),
                            }],
                        },
                    ],
                },
            ],
        }));
    }

    let _ = VOID_TYPE;
    Some(out_prog)
}
