//! Infer a reply selector from a direct request or a stable local Ref.
//! Resolve before module linking and specialization so inferred selectors
//! follow the same nominal Handler resolution as explicit receive selectors.
use crate::{Actor, ComprehensionOutput, Diagnostic, Expr, Function, Item, MatchArm, Pattern, Program, Qualifier, Statement};
use std::collections::{HashMap, HashSet};

pub(super) const PREFIX: &str = "__cel_receive_inferred_";

pub(super) fn unresolved(position: usize, reference: Expr, timeout: Expr) -> Expr {
    Expr::Call {
        callee: Box::new(Expr::Variable(format!("{PREFIX}{position}"))),
        arguments: vec![reference, timeout],
    }
}

/// Expand the builtin GenServer request after its module has been identified.
pub fn expand_gen_server_call(mut arguments: Vec<Expr>) -> Result<Expr, &'static str> {
    let library_call = |name: &str, arguments| Expr::Call {
        callee: Box::new(Expr::Field {
            base: Box::new(Expr::Variable("std_gen_server".into())),
            name: name.into(),
        }),
        arguments,
    };
    let timeout = match arguments.len() {
        2 => library_call("default_timeout_ms", vec![]),
        3 => arguments.pop().unwrap(),
        _ => return Err("gen_server:call expects (actor, message[, timeout_ms])"),
    };
    let Some(selector) = message_selector(&arguments[1]).cloned() else {
        return Err("gen_server:call expects an Actor::Handler(...) message");
    };
    let call = |name: &str, arguments| Expr::Call {
        callee: Box::new(Expr::Variable(name.into())), arguments,
    };
    let binding = format!("{}request", crate::RECEIVE_BINDING_PREFIX);
    let local = Expr::Variable(binding.clone());
    let reply = call("receive", vec![local.clone(), selector, timeout]);
    let success = library_call("finish_call", vec![local.clone(), reply]);
    let failure = call("Err", vec![call("std_gen_server::CallError::Exit", vec![local])]);
    Ok(Expr::Case {
        scrutinee: Box::new(call("try_request", arguments)),
        arms: vec![
            MatchArm { pattern: Pattern::Variant { name: "Ok".into(), binding: Some(binding.clone()) }, body: vec![Statement::Expr(success)] },
            MatchArm { pattern: Pattern::Variant { name: "Err".into(), binding: Some(binding) }, body: vec![Statement::Expr(failure)] },
        ],
    })
}

/// Expand declarative `supervisor:configure/start_child/start/stop` calls into
/// typed local Actor supervision operations before module linking completes.
pub fn expand_supervisor_call(module: &str, op: &str, mut arguments: Vec<Expr>) -> Result<Expr, &'static str> {
    let sup_call = |name: &str, args| Expr::Call {
        callee: Box::new(Expr::Field {
            base: Box::new(Expr::Variable(module.into())),
            name: name.into(),
        }),
        arguments: args,
    };
    let call = |name: &str, args| Expr::Call {
        callee: Box::new(Expr::Variable(name.into())),
        arguments: args,
    };
    let field = |var: &str, name: &str| Expr::Field {
        base: Box::new(Expr::Variable(var.into())),
        name: name.into(),
    };
    let block = |body: Vec<Statement>| Expr::Case {
        scrutinee: Box::new(Expr::Boolean(true)),
        arms: vec![MatchArm { pattern: Pattern::Wildcard, body }],
    };
    let supervise_from_var = |child_actor: Expr, spec_var: &str| {
        call(
            "supervise",
            vec![
                child_actor,
                sup_call("restart_name", vec![field(spec_var, "restart")]),
                field(spec_var, "max_restarts"),
                field(spec_var, "window_ms"),
                field(spec_var, "shutdown_ms"),
            ],
        )
    };
    match op {
        "stop" => {
            if arguments.len() != 1 {
                return Err("supervisor:stop expects (SupervisorActor)");
            }
            Ok(call("stop_children", arguments))
        }
        "info" => {
            if arguments.len() != 1 {
                return Err("supervisor:info expects (SupervisorActor)");
            }
            Ok(call("supervision_info", arguments))
        }
        "configure" => {
            if arguments.len() != 2 {
                return Err("supervisor:configure expects (SupervisorActor, SupFlags)");
            }
            let flags = arguments.pop().unwrap();
            let sup_actor = arguments.pop().unwrap();
            let fvar = "__cel_sup_flags";
            Ok(block(vec![
                Statement::Let { name: fvar.into(), ty: None, value: flags },
                Statement::Expr(call(
                    "supervision",
                    vec![
                        sup_actor,
                        sup_call("strategy_name", vec![field(fvar, "strategy")]),
                        field(fvar, "max_restarts"),
                        sup_call("window_ms", vec![Expr::Variable(fvar.into())]),
                    ],
                )),
            ]))
        }
        "start_child" => {
            if arguments.len() != 2 {
                return Err("supervisor:start_child expects (ChildActor, ChildSpec)");
            }
            let spec = arguments.pop().unwrap();
            let child_actor = arguments.pop().unwrap();
            let svar = "__cel_sup_spec";
            Ok(block(vec![
                Statement::Let { name: svar.into(), ty: None, value: spec },
                Statement::Expr(supervise_from_var(child_actor, svar)),
            ]))
        }
        "start" => {
            if arguments.len() != 4 {
                return Err("supervisor:start expects (SupervisorActor, SupFlags, ChildActor, specs)");
            }
            let specs = arguments.pop().unwrap();
            let child_actor = arguments.pop().unwrap();
            let flags = arguments.pop().unwrap();
            let sup_actor = arguments.pop().unwrap();
            let Expr::Variable(ref child_name) = child_actor else {
                return Err("supervisor:start expects a ChildActor type name as 3rd argument");
            };
            let fvar = "__cel_sup_flags";
            let out = "__cel_sup_out";
            let out_ty = crate::Type {
                name: "Vec".into(),
                arguments: vec![crate::Type {
                    name: "ChildRef".into(),
                    arguments: vec![crate::Type { name: child_name.clone(), arguments: Vec::new() }],
                }],
            };
            let mut body = vec![
                Statement::Let { name: fvar.into(), ty: None, value: flags },
                Statement::Expr(call(
                    "supervision",
                    vec![
                        sup_actor,
                        sup_call("strategy_name", vec![field(fvar, "strategy")]),
                        field(fvar, "max_restarts"),
                        sup_call("window_ms", vec![Expr::Variable(fvar.into())]),
                    ],
                )),
                Statement::Let {
                    name: out.into(),
                    ty: Some(out_ty),
                    value: call("vec_new", vec![]),
                },
            ];
            match specs {
                Expr::Array(items) => {
                    for (idx, item) in items.into_iter().enumerate() {
                        let svar = format!("__cel_sup_spec_{idx}");
                        body.push(Statement::Let { name: svar.clone(), ty: None, value: item });
                        body.push(Statement::Expr(call(
                            "vec_push",
                            vec![Expr::Variable(out.into()), supervise_from_var(child_actor.clone(), &svar)],
                        )));
                    }
                }
                other => {
                    let svar = "__cel_sup_spec";
                    body.push(Statement::For {
                        name: svar.into(),
                        iterable: other,
                        body: vec![Statement::Expr(call(
                            "vec_push",
                            vec![Expr::Variable(out.into()), supervise_from_var(child_actor, svar)],
                        ))],
                    });
                }
            }
            body.push(Statement::Expr(Expr::Variable(out.into())));
            Ok(block(body))
        }
        _ => Err("unknown supervisor expansion"),
    }
}

type Scope = HashMap<String, Option<Expr>>;
pub type ReplySelectors = HashMap<String, Expr>;

fn unwrap(expr: &Expr) -> &Expr {
    match expr {
        Expr::Group(value) => unwrap(value),
        Expr::Unary { operator, operand } if operator == "await" => unwrap(operand),
        _ => expr,
    }
}

fn direct_call<'a>(expr: &'a Expr, scope: &Scope) -> Option<(&'a str, &'a [Expr])> {
    let Expr::Call { callee, arguments } = unwrap(expr) else { return None };
    let Expr::Variable(name) = unwrap(callee) else { return None };
    (!scope.contains_key(name)).then_some((name, arguments))
}

fn message_selector(message: &Expr) -> Option<&Expr> {
    let Expr::Call { callee, .. } = unwrap(message) else { return None };
    match callee.as_ref() {
        Expr::Variable(name) if name.contains("::") => Some(callee),
        Expr::Typed { expression, .. } if matches!(expression.as_ref(), Expr::Variable(name) if name.contains("::")) =>
            Some(callee),
        _ => None,
    }
}

fn origin<'a>(reference: &'a Expr, scope: &'a Scope) -> Option<&'a Expr> {
    match unwrap(reference) {
        Expr::Variable(name) => scope.get(name)?.as_ref(),
        Expr::Unary { operator, operand } if operator == "try" => {
            match direct_call(operand, scope)? {
                ("try_request", [_, message]) => message_selector(message),
                _ => None,
            }
        }
        value => match direct_call(value, scope)? {
            ("request" | "remote_request", [_, message]) => message_selector(message),
            ("clone", [reference]) => origin(reference, scope),
            _ => None,
        },
    }
}

fn place_root(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Variable(name) => Some(name),
        Expr::Group(base) | Expr::Field { base, .. } | Expr::Index { base, .. } => place_root(base),
        _ => None,
    }
}

#[derive(Default)]
struct Resolver {
    collecting: bool,
    mutable: HashSet<String>,
    diagnostics: Vec<Diagnostic>,
}

impl Resolver {
    fn shell_entry(&mut self, function: &mut Function, retained: &ReplySelectors) -> ReplySelectors {
        let mut scope: Scope = function.params.iter().map(|param|
            (param.name.clone(), retained.get(&param.name).cloned())).collect();
        for statement in &mut function.body {
            self.mutable.clear();
            self.collecting = true;
            self.body(std::slice::from_mut(statement), &mut Scope::new());
            self.collecting = false;
            // A direct assignment publishes a new origin. Other potentially
            // conditional writes invalidate the affected origins.
            let assignment = match statement {
                Statement::Expr(Expr::Binary { operator, left, right }) if operator == "=" => {
                    if let Expr::Variable(name) = left.as_ref() {
                        Some((name.clone(), origin(right, &scope).cloned()))
                    } else { None }
                }
                _ => None,
            };
            for name in &self.mutable { scope.insert(name.clone(), None); }
            self.body(std::slice::from_mut(statement), &mut scope);
            if let Some((name, selector)) = assignment { scope.insert(name, selector); }
        }
        scope.into_iter().filter_map(|(name, selector)| selector.map(|selector| (name, selector))).collect()
    }

    fn function(&mut self, function: &mut Function) {
        self.resolve_body(&mut function.body, function.params.iter().map(|param| param.name.as_str()));
    }

    fn resolve_body<'a>(&mut self, body: &mut [Statement], unknown: impl Iterator<Item = &'a str>) {
        self.mutable.clear();
        self.collecting = true;
        self.body(body, &mut Scope::new());
        self.collecting = false;
        let mut scope = unknown.map(|name| (name.to_owned(), None)).collect();
        self.body(body, &mut scope);
    }

    fn body(&mut self, body: &mut [Statement], scope: &mut Scope) {
        for statement in body {
            match statement {
                Statement::Let { name, value, .. } => {
                    self.expr(value, scope);
                    if !self.collecting {
                        let selector = if self.mutable.contains(name) { None } else { origin(value, scope).cloned() };
                        scope.insert(name.clone(), selector);
                    }
                }
                Statement::Expr(value) | Statement::Return(Some(value)) => self.expr(value, scope),
                Statement::Block(body) => self.body(body, &mut scope.clone()),
                Statement::If { condition, then_body, else_body } => {
                    self.expr(condition, scope);
                    self.body(then_body, &mut scope.clone());
                    self.body(else_body, &mut scope.clone());
                }
                Statement::While { condition, body } => {
                    self.expr(condition, scope);
                    self.body(body, &mut scope.clone());
                }
                Statement::For { name, iterable, body } => {
                    self.expr(iterable, scope);
                    let mut inner = scope.clone();
                    inner.insert(name.clone(), None);
                    self.body(body, &mut inner);
                }
                Statement::Match { scrutinee, arms } => self.arms(scrutinee, arms, scope),
                Statement::Return(None) | Statement::Break | Statement::Continue => {}
            }
        }
    }

    fn arms(&mut self, scrutinee: &mut Expr, arms: &mut [MatchArm], scope: &Scope) {
        self.expr(scrutinee, scope);
        for arm in arms {
            let mut inner = scope.clone();
            if let Pattern::Variant { binding: Some(name), .. } = &arm.pattern {
                inner.insert(name.clone(), None);
            }
            self.body(&mut arm.body, &mut inner);
        }
    }

    fn expr(&mut self, expr: &mut Expr, scope: &Scope) {
        match expr {
            Expr::Case { scrutinee, arms } => self.arms(scrutinee, arms, scope),
            Expr::Try(t) => {
                self.body(&mut t.body, &mut scope.clone());
                if let Some((scrut, matcher)) = &mut t.of_matcher {
                    let mut inner = scope.clone();
                    inner.insert(scrut.clone(), None);
                    self.expr(matcher, &inner);
                }
                if let Some((scrut, _, matcher)) = &mut t.catch_matcher {
                    let mut inner = scope.clone();
                    inner.insert(scrut.clone(), None);
                    self.expr(matcher, &inner);
                }
                self.body(&mut t.after_body, &mut scope.clone());
            }
            Expr::Call { callee, arguments } => {
                self.expr(callee, scope);
                for argument in arguments.iter_mut() { self.expr(argument, scope); }
                if !self.collecting {
                    if let Expr::Variable(name) = callee.as_mut() {
                        if let Some(position) = name.strip_prefix(PREFIX).and_then(|position| position.parse::<usize>().ok()) {
                            if let Some(selector) = arguments.first().and_then(|reference| origin(reference, scope)).cloned() {
                                arguments.insert(1, selector);
                                *name = "receive".into();
                            } else {
                                self.diagnostics.push(Diagnostic {
                                    span: position..position + "receive".len(),
                                    message: "cannot infer reply selector from this Ref; use receive ref, Actor::Handler of ...".into(),
                                });
                            }
                        }
                    }
                }
            }
            Expr::Binary { operator, left, right } => {
                if self.collecting && matches!(operator.as_str(), "=" | "+=" | "-=" | "*=" | "/=" | "%=") {
                    self.mark_mutable(left);
                }
                self.expr(left, scope);
                self.expr(right, scope);
            }
            Expr::Unary { operator, operand } => {
                if self.collecting && operator == "&" { self.mark_mutable(operand); }
                self.expr(operand, scope);
            }
            Expr::Field { base, .. } | Expr::Group(base) | Expr::Typed { expression: base, .. } =>
                self.expr(base, scope),
            Expr::Index { base, index } => {
                self.expr(base, scope);
                self.expr(index, scope);
            }
            Expr::Slice { base, start, end } => {
                self.expr(base, scope);
                for bound in start.iter_mut().chain(end) { self.expr(bound, scope); }
            }
            Expr::Array(values) | Expr::BinaryLiteral(values) => {
                for value in values { self.expr(value, scope); }
            }
            Expr::Record { fields, .. } => {
                for (_, value) in fields { self.expr(value, scope); }
            }
            Expr::MapLiteral(entries) => {
                for (key, value) in entries { self.expr(key, scope); self.expr(value, scope); }
            }
            Expr::Comprehension { qualifiers, output } => {
                let mut inner = scope.clone();
                for qualifier in qualifiers {
                    match qualifier {
                        Qualifier::Generate { name, iterable } | Qualifier::BinaryGenerate { name, iterable } => {
                            self.expr(iterable, &inner);
                            inner.insert(name.clone(), None);
                        }
                        Qualifier::MapGenerate { key, value, iterable } => {
                            self.expr(iterable, &inner);
                            inner.insert(key.clone(), None);
                            inner.insert(value.clone(), None);
                        }
                        Qualifier::Filter(condition) => self.expr(condition, &inner),
                    }
                }
                match output {
                    ComprehensionOutput::List(value) => self.expr(value, &inner),
                    ComprehensionOutput::Map { key, value } => { self.expr(key, &inner); self.expr(value, &inner); }
                    ComprehensionOutput::Binary(values) => for value in values { self.expr(value, &inner); },
                }
            }
            Expr::Integer(_) | Expr::UnsignedInteger(_) | Expr::WideInteger(_) | Expr::Char(_) | Expr::Float(_) | Expr::Boolean(_) | Expr::String(_) | Expr::Atom(_) | Expr::Variable(_) => {}
        }
    }

    fn mark_mutable(&mut self, expr: &Expr) {
        if let Some(name) = place_root(expr) { self.mutable.insert(name.to_owned()); }
    }

    fn actor(&mut self, actor: &mut Actor) {
        for handler in &mut actor.handlers {
            self.resolve_body(
                &mut handler.body,
                actor.params.iter().chain(&handler.params).map(|param| param.name.as_str()),
            );
        }
        self.mutable.clear();
        let scope = actor.params.iter().map(|param| (param.name.clone(), None)).collect();
        for field in &mut actor.state { self.expr(&mut field.initial, &scope); }
        for upgrade in &mut actor.upgrades {
            self.resolve_body(&mut upgrade.body, std::iter::once(upgrade.old_parameter.as_str()));
        }
    }
}

pub(super) fn resolve(program: &mut Program, entry: Option<(&str, &ReplySelectors)>) -> Result<ReplySelectors, Vec<Diagnostic>> {
    let mut resolver = Resolver::default();
    let mut selectors = ReplySelectors::new();
    for item in &mut program.items {
        match item {
            Item::Function(function) => {
                if let Some((_, retained)) = entry.filter(|(name, _)| *name == function.name) {
                    selectors = resolver.shell_entry(function, retained);
                } else { resolver.function(function); }
            }
            Item::Actor(actor) => resolver.actor(actor),
        }
    }
    for declaration in &mut program.traits {
        for method in &mut declaration.methods { resolver.function(&mut method.function); }
    }
    for declaration in &mut program.impls {
        for method in &mut declaration.methods { resolver.function(method); }
    }
    if resolver.diagnostics.is_empty() { Ok(selectors) } else { Err(resolver.diagnostics) }
}

#[cfg(test)]
mod tests {
    use crate::parse;

    #[test]
    fn an_unknown_or_reassigned_ref_requires_an_explicit_selector() {
        for source in [
            "f(r:Ref):Result<i64,String> -> receive r of n -> Ok(n) after 10 -> Ok(0) end.",
            "f():Result<i64,String> -> r=make_ref(), receive r of n -> Ok(n) after 10 -> Ok(0) end.",
            "f(flag:bool,w:ActorRef<Worker>):Result<i64,String> ->
                r=request(w,Worker::Double(21)),
                if flag -> r=request(w,Worker::Other()) end,
                receive r of n -> Ok(n) after 10 -> Ok(0) end
            .",
        ] {
            assert!(parse(source).unwrap_err().iter().any(|error| error.message.contains("cannot infer reply selector")));
        }
        assert!(parse("f(r:Ref):Result<i64,String> ->
            receive r, Worker::Double of n -> Ok(n) after 10 -> Ok(0) end
        .").is_ok());
    }
}
