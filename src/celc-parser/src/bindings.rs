//! Resolve source assignment names before type, ownership and Ref-origin checks.
use super::*;
use list_patterns::{CASE_BIND, MATCH_BIND, PREFIX};

// A case capture can hide an outer name for the duration of one guard or arm.
#[derive(Default)]
struct Scope {
    names: HashMap<String, Option<String>>,
    undo: Vec<(String, Option<Option<String>>)>,
    depth: usize,
}
impl Scope {
    fn get(&self, name: &str) -> Option<&Option<String>> { self.names.get(name) }
    fn insert(&mut self, name: String, alias: Option<String>) {
        if self.depth == 0 { self.names.insert(name, alias); }
        else {
            let previous = self.names.insert(name.clone(), alias);
            self.undo.push((name, previous));
        }
    }
    fn enter(&mut self) -> usize { self.depth += 1; self.undo.len() }
    fn leave(&mut self, mark: usize) {
        while self.undo.len() > mark {
            let (name, previous) = self.undo.pop().expect("scope undo");
            match previous {
                Some(alias) => { self.names.insert(name, alias); }
                None => { self.names.remove(&name); }
            }
        }
        self.depth -= 1;
    }
}
impl FromIterator<(String, Option<String>)> for Scope {
    fn from_iter<T: IntoIterator<Item=(String, Option<String>)>>(iter: T) -> Self {
        Self { names: iter.into_iter().collect(), ..Self::default() }
    }
}

#[derive(Default)]
struct Resolver {
    next_temporary: usize,
    next_capture_lambda: usize,
    lambda_templates: HashMap<String, Function>,
    resolved_lambdas: Vec<Function>,
    resolved_plain: HashSet<String>,
    free_vars: Option<Vec<String>>,
}

impl Resolver {
    fn record_free(&mut self, name: &str) {
        if name == "None" || name == "_" { return; }
        if let Some(free) = &mut self.free_vars {
            if !free.iter().any(|existing| existing == name) {
                free.push(name.to_owned());
            }
        }
    }

    fn function(&mut self, function: &mut Function, implicit: Option<&str>) {
        self.next_temporary = 0;
        let mut scope = function.params.iter().map(|param| (param.name.clone(), None)).collect::<Scope>();
        if let Some(name) = implicit { scope.insert(name.to_owned(), None); }
        self.body(&mut function.body, &mut scope, &[]);
    }

    fn scoped_body(&mut self, body: &mut Vec<Statement>, scope: &mut Scope, enclosing: &[&Scope]) {
        let mark=scope.enter();
        self.body(body, scope, enclosing);
        scope.leave(mark);
    }

    fn body(&mut self, body: &mut Vec<Statement>, scope: &mut Scope, enclosing: &[&Scope]) {
        let mut resolved = Vec::with_capacity(body.len());
        for statement in std::mem::take(body) {
            match statement {
                Statement::Let { name, ty, mut value } => {
                    self.expr(&mut value, scope, enclosing);
                    let pattern_binding = match &mut value {
                        Expr::Call { callee, arguments } if arguments.len() == 1 => match callee.as_ref() {
                            Expr::Variable(marker) if marker == MATCH_BIND || marker == CASE_BIND =>
                                arguments.pop().map(|input| (marker == MATCH_BIND, input)),
                            _ => None,
                        },
                        _ => None,
                    };
                    if let Some((assignment, input)) = pattern_binding {
                        value = input;
                        if let Some(alias) = scope.get(&name) {
                            if assignment {
                                if let Some(ty) = ty {
                                    let temporary = format!("{PREFIX}_typed_assignment_{}", self.next_temporary);
                                    self.next_temporary += 1;
                                    resolved.push(Statement::Let { name: temporary.clone(), ty: Some(ty), value });
                                    value = Expr::Variable(temporary);
                                }
                                resolved.push(Statement::Expr(Expr::Binary {
                                    operator: "=".into(), left: Box::new(Expr::Variable(alias.clone().unwrap_or(name))), right: Box::new(value),
                                }));
                            } else {
                                let local = format!("{PREFIX}_case_binding_{}", self.next_temporary);
                                self.next_temporary += 1;
                                scope.insert(name, Some(local.clone()));
                                resolved.push(Statement::Let { name: local, ty, value });
                            }
                            continue;
                        }
                    }
                    scope.insert(name.clone(), None);
                    resolved.push(Statement::Let { name, ty, value });
                }
                mut statement => {
                    match &mut statement {
                        Statement::Expr(value) | Statement::Return(Some(value)) => self.expr(value, scope, enclosing),
                        Statement::Block(body) => self.scoped_body(body, scope, enclosing),
                        Statement::If { condition, then_body, else_body } => {
                            self.expr(condition, scope, enclosing);
                            self.scoped_body(then_body, scope, enclosing);
                            self.scoped_body(else_body, scope, enclosing);
                        }
                        Statement::While { condition, body } => {
                            self.expr(condition, scope, enclosing);
                            self.scoped_body(body, scope, enclosing);
                        }
                        Statement::For { name, iterable, body } => {
                            self.expr(iterable, scope, enclosing);
                            let mark = scope.enter();
                            scope.insert(name.clone(), None);
                            self.body(body, scope, enclosing);
                            scope.leave(mark);
                        }
                        Statement::Match { scrutinee, arms } => self.arms(scrutinee, arms, scope, enclosing),
                        _ => {}
                    }
                    resolved.push(statement);
                }
            }
        }
        *body = resolved;
    }

    fn arms(&mut self, scrutinee: &mut Expr, arms: &mut [MatchArm], scope: &mut Scope, enclosing: &[&Scope]) {
        self.expr(scrutinee, scope, enclosing);
        for arm in arms {
            let mark=scope.enter();
            if let Pattern::Variant { binding: Some(name), .. } = &arm.pattern {
                scope.insert(name.clone(), None);
            }
            self.body(&mut arm.body, scope, enclosing);
            scope.leave(mark);
        }
    }

    fn expr(&mut self, expr: &mut Expr, scope: &mut Scope, enclosing: &[&Scope]) {
        match expr {
            Expr::Variable(name) => {
                if let Some(alias) = scope.get(name) {
                    if let Some(local) = alias { name.clone_from(local); }
                } else {
                    self.record_free(name);
                }
            }
            Expr::Case { scrutinee, arms } => self.arms(scrutinee, arms, scope, enclosing),
            Expr::Try(t) => {
                let mark = scope.enter();
                self.body(&mut t.body, scope, enclosing);
                scope.leave(mark);
                if let Some((of_var, of_expr)) = &mut t.of_matcher {
                    let mark = scope.enter();
                    scope.insert(of_var.clone(), None);
                    self.expr(of_expr, scope, enclosing);
                    scope.leave(mark);
                }
                if let Some((catch_var, _, catch_expr)) = &mut t.catch_matcher {
                    let mark = scope.enter();
                    scope.insert(catch_var.clone(), None);
                    self.expr(catch_expr, scope, enclosing);
                    scope.leave(mark);
                }
                if !t.after_body.is_empty() {
                    let mark = scope.enter();
                    self.body(&mut t.after_body, scope, enclosing);
                    scope.leave(mark);
                }
            }
            Expr::Call { callee, arguments } => {
                if matches!(callee.as_ref(), Expr::Variable(name) if name == "fn_ref") {
                    if let Some((Expr::Variable(target), explicit)) = arguments.split_first_mut() {
                        if is_anonymous_name(target) {
                            if let Some(mut lambda) = self.lambda_templates.get(target).cloned() {
                                for argument in explicit.iter_mut() {
                                    self.expr(argument, scope, enclosing);
                                }
                                let explicit_count = explicit.len();
                                let mut inner_scope = lambda.params.iter().map(|p| (p.name.clone(), None)).collect::<Scope>();
                                let mut next_enclosing = Vec::with_capacity(enclosing.len() + 1);
                                next_enclosing.push(&*scope);
                                next_enclosing.extend_from_slice(enclosing);
                                let saved_free = self.free_vars.replace(Vec::new());
                                let saved_temp = self.next_temporary;
                                self.next_temporary = 0;
                                self.body(&mut lambda.body, &mut inner_scope, &next_enclosing);
                                self.next_temporary = saved_temp;
                                let raw_free = self.free_vars.take().unwrap_or_default();
                                self.free_vars = saved_free;

                                let mut captured = Vec::new();
                                for name in raw_free {
                                    if next_enclosing.iter().any(|s| s.get(&name).is_some()) {
                                        captured.push(name);
                                    }
                                }
                                if !captured.is_empty() {
                                    let new_name = format!("{}_cap{}", lambda.name, self.next_capture_lambda);
                                    self.next_capture_lambda += 1;
                                    lambda.name = new_name.clone();
                                    for (idx, var) in captured.into_iter().enumerate() {
                                        let ty_param = format!("{LAMBDA_CAPTURE}{idx}");
                                        lambda.params.insert(
                                            explicit_count + idx,
                                            Parameter {
                                                name: var.clone(),
                                                ty: Type { name: ty_param.clone(), arguments: Vec::new() },
                                            },
                                        );
                                        lambda.type_params.push(ty_param);
                                        lambda.type_bounds.push(None);
                                        let mut arg = Expr::Variable(var);
                                        self.expr(&mut arg, scope, enclosing);
                                        arguments.push(arg);
                                    }
                                    if let Some(Expr::Variable(target)) = arguments.first_mut() {
                                        *target = new_name;
                                    }
                                    self.resolved_lambdas.push(lambda);
                                } else if self.resolved_plain.insert(lambda.name.clone()) {
                                    self.resolved_lambdas.push(lambda);
                                }
                                return;
                            }
                        }
                    }
                }
                self.expr(callee, scope, enclosing);
                for argument in arguments { self.expr(argument, scope, enclosing); }
            }
            Expr::Binary { left, right, .. } | Expr::Index { base: left, index: right } => {
                self.expr(left, scope, enclosing);
                self.expr(right, scope, enclosing);
            }
            Expr::Unary { operand, .. } | Expr::Group(operand) |
            Expr::Typed { expression: operand, .. } | Expr::Field { base: operand, .. } => self.expr(operand, scope, enclosing),
            Expr::Slice { base, start, end } => {
                self.expr(base, scope, enclosing);
                for bound in start.iter_mut().chain(end) { self.expr(bound, scope, enclosing); }
            }
            Expr::Record { fields, .. } => for (_, value) in fields { self.expr(value, scope, enclosing); },
            Expr::Array(values) | Expr::BinaryLiteral(values) => for value in values { self.expr(value, scope, enclosing); },
            Expr::MapLiteral(entries) => for (key, value) in entries {
                self.expr(key, scope, enclosing);
                self.expr(value, scope, enclosing);
            },
            Expr::Comprehension { output, qualifiers } => {
                let mark=scope.enter();
                for qualifier in qualifiers {
                    match qualifier {
                        Qualifier::Generate { name, iterable } | Qualifier::BinaryGenerate { name, iterable } => {
                            self.expr(iterable, scope, enclosing);
                            scope.insert(name.clone(), None);
                        }
                        Qualifier::MapGenerate { key, value, iterable } => {
                            self.expr(iterable, scope, enclosing);
                            scope.insert(key.clone(), None);
                            scope.insert(value.clone(), None);
                        }
                        Qualifier::Filter(condition) => self.expr(condition, scope, enclosing),
                    }
                }
                match output {
                    ComprehensionOutput::List(value) => self.expr(value, scope, enclosing),
                    ComprehensionOutput::Map { key, value } => {
                        self.expr(key, scope, enclosing);
                        self.expr(value, scope, enclosing);
                    }
                    ComprehensionOutput::Binary(values) => for value in values { self.expr(value, scope, enclosing); },
                }
                scope.leave(mark);
            }
            _ => {}
        }
    }
}

pub(super) fn resolve(program: &mut Program) {
    let mut resolver = Resolver::default();
    let mut kept_items = Vec::with_capacity(program.items.len());
    for item in std::mem::take(&mut program.items) {
        match item {
            Item::Function(function) if is_anonymous_name(&function.name) => {
                resolver.lambda_templates.insert(function.name.clone(), function);
            }
            other => kept_items.push(other),
        }
    }
    program.items = kept_items;
    for item in &mut program.items {
        match item {
            Item::Function(function) => resolver.function(function, None),
            Item::Actor(actor) => {
                let mut scope = actor.params.iter().map(|param| (param.name.clone(), None)).collect();
                for field in &mut actor.state { resolver.expr(&mut field.initial, &mut scope, &[]); }
                for handler in &mut actor.handlers { resolver.function(handler, Some("state")); }
                for upgrade in &mut actor.upgrades {
                    let mut scope=std::iter::once((upgrade.old_parameter.clone(),None)).collect();
                    resolver.body(&mut upgrade.body, &mut scope, &[]);
                }
            }
        }
    }
    for declaration in &mut program.traits {
        for method in &mut declaration.methods { resolver.function(&mut method.function, None); }
    }
    for declaration in &mut program.impls {
        for method in &mut declaration.methods { resolver.function(method, None); }
    }
    let remaining = std::mem::take(&mut resolver.lambda_templates);
    for (name, mut lambda) in remaining {
        if !resolver.resolved_plain.contains(&name)
            && !resolver.resolved_lambdas.iter().any(|f| f.name == name)
        {
            // Keep any unreferenced template only if not replaced by a captured variant
            let replaced = resolver.resolved_lambdas.iter().any(|f| f.name.starts_with(&format!("{name}_cap")));
            if !replaced {
                let mut scope = lambda.params.iter().map(|p| (p.name.clone(), None)).collect::<Scope>();
                resolver.body(&mut lambda.body, &mut scope, &[]);
                resolver.resolved_lambdas.push(lambda);
            }
        }
    }
    program.items.extend(resolver.resolved_lambdas.into_iter().map(Item::Function));
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scope_undo_restores_shadowed_and_absent_names() {
        let mut scope=Scope::default();
        scope.insert("outer".into(),Some("original".into()));
        let first=scope.enter();
        scope.insert("outer".into(),None);
        scope.insert("local".into(),Some("inner".into()));
        let second=scope.enter();
        scope.insert("local".into(),None);
        scope.leave(second);
        assert_eq!(scope.get("local"),Some(&Some("inner".into())));
        scope.leave(first);
        assert_eq!(scope.get("outer"),Some(&Some("original".into())));
        assert!(scope.get("local").is_none());
    }
}
