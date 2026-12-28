//! Expand transparent aliases before type checking and specialization.
use super::*;
use std::collections::HashMap;

pub fn builtin_type(name: &str) -> bool {
    narrow::NarrowInt::from_name(name).is_some() || matches!(name,
        TUPLE_TYPE | VOID_TYPE | "Heap" | "Owned" | "Shared" | "Fn" | "Ref" |
        "i64" | "u64" | "i128" | "u128" | "f32" | "f64" | "bool" | "atom" | "char" |
        "String" | "string" | "Text" | "Option" | "Result" | "Array" | "Slice" | "Vec" |
        "Map" | "Binary" | "Json" | "Pid" | "TimerRef" | "Timeout" | "ExitReason" | "ProcessInfo" |
        "ActorRef" | "MonitorRef" | "ChildRef" | "RemoteRef" | "RequestRef" |
        "RemoteMonitorRef" | "ActorExit" | "ActorExitSignal" | "SupervisionInfo" |
        "ChildInfo" | "NodeInfo" | "NodeMonitorRef" | "NodeDown" | "RemoteActorDown")
}

type ResolvedAliases=std::cell::RefCell<HashMap<(Type,Vec<String>),Type>>;
struct Aliases<'a> {
    definitions: HashMap<&'a str, &'a TypeAlias>,
    nominal: Option<HashMap<&'a str, usize>>,
    resolved:ResolvedAliases,
    cached_bytes:std::cell::Cell<usize>,
    expanded_bytes:std::cell::Cell<usize>,
}

fn limit(depth: usize, remaining: &mut usize) -> Result<(), String> {
    let max_depth = crate::value_limits::max_type_depth().unwrap_or(crate::value_limits::DEFAULT_MAX_TYPE_DEPTH);
    if depth >= max_depth || *remaining == 0 {
        return Err(format!("expanded type alias exceeds configured depth ({max_depth}) or node budget"));
    }
    *remaining -= 1;
    Ok(())
}

fn copy_type(ty: &Type, depth: usize, remaining: &mut usize) -> Result<Type, String> {
    limit(depth, remaining)?;
    Ok(Type {
        name: ty.name.clone(),
        arguments: ty.arguments.iter().map(|arg| copy_type(arg, depth + 1, remaining))
            .collect::<Result<_, _>>()?,
    })
}

// Cache size is bounded by owned type memory, not just entry count.
const MAX_CACHE_BYTES:usize=32*1024*1024;
fn type_bytes(ty:&Type)->usize{
    let mut pending=vec![ty];
    let mut bytes=0usize;
    while let Some(t)=pending.pop(){
        bytes=bytes.saturating_add(std::mem::size_of::<Type>()).saturating_add(t.name.len());
        pending.extend(&t.arguments);
    }
    bytes
}

impl<'a> Aliases<'a> {
    fn ty(&self, ty: &Type, parameters: &[String]) -> Result<Type, String> {
        let input_bytes=type_bytes(ty).saturating_add(parameters.iter().map(|n|std::mem::size_of::<String>()+n.len()).sum::<usize>());
        // Large keys are resolved without retaining another deep copy.
        let key=(input_bytes<=64*1024).then(||(ty.clone(),parameters.to_vec()));
        if let Some(key)=&key{
            if let Some(resolved)=self.resolved.borrow().get(key){
                self.charge_expansion(type_bytes(resolved))?;
                return Ok(resolved.clone());
            }
        }
        let names = parameters.iter().map(|name| Type { name: name.clone(), arguments: vec![] })
            .collect::<Vec<_>>();
        let bindings = parameters.iter().map(String::as_str).zip(&names).collect();
        let resolved=self.resolve(ty, &bindings, &mut vec![], 0, &mut 4096)?;
        let output_bytes=type_bytes(&resolved);
        self.charge_expansion(output_bytes)?;
        if let Some(key)=key{
            let cost=input_bytes.saturating_add(output_bytes);
            let next=self.cached_bytes.get().saturating_add(cost);
            let mut cache=self.resolved.borrow_mut();
            if cache.len()<16384&&next<=MAX_CACHE_BYTES{
                cache.insert(key,resolved.clone());
                self.cached_bytes.set(next);
            }
        }
        Ok(resolved)
    }
    fn charge_expansion(&self,bytes:usize)->Result<(),String>{
        let next=self.expanded_bytes.get().saturating_add(bytes);
        if next>ast_budget::MAX_AST_BYTES{return Err("type alias expansion byte budget exceeded".into());}
        self.expanded_bytes.set(next);
        Ok(())
    }

    fn resolve(&self, ty: &Type, bindings: &HashMap<&str, &Type>, active: &mut Vec<&'a str>,
        depth: usize, remaining: &mut usize) -> Result<Type, String> {
        limit(depth, remaining)?;
        let name = ty.name.as_str();
        if let Some(value) = bindings.get(name) {
            if !ty.arguments.is_empty() { return Err(format!("type parameter {name} takes no arguments")); }
            return copy_type(value, depth, remaining);
        }
        let arguments = ty.arguments.iter().enumerate().map(|(index, arg)| {
            if name == "Array" && index == 1 { return Ok(arg.clone()); }
            self.resolve(arg, bindings, active, depth + 1, remaining)
        }).collect::<Result<Vec<_>, _>>()?;
        if let Some(alias) = self.definitions.get(name) {
            let name = alias.name.as_str();
            if arguments.len() != alias.type_params.len() {
                return Err(format!("type alias {name} expects {} type arguments, got {}",
                    alias.type_params.len(), arguments.len()));
            }
            if active.contains(&name) {
                return Err(format!("cyclic type alias: {} -> {name}", active.join(" -> ")));
            }
            let bindings = alias.type_params.iter().map(String::as_str).zip(&arguments).collect();
            active.push(name);
            let expanded = self.resolve(&alias.target, &bindings, active, depth, remaining);
            active.pop();
            let expanded = expanded?;
            if expanded.name == VOID_TYPE {
                return Err("type aliases name value types; use void directly for a function with no result".into());
            }
            return Ok(expanded);
        }
        if let Some(nominal) = self.nominal.as_ref().filter(|_| !active.is_empty()) {
            let expected = if let Some(arity) = nominal.get(name) {
                Some(*arity)
            } else {
                match name {
                    "Option" | "Slice" | "Vec" | "Heap" | "Owned" | "Shared" | "ActorRef" => Some(1),
                    "Result" | "Array" | "Map" => Some(2),
                    "Pid" | "MonitorRef" if arguments.len() <= 1 => None,
                    "Pid" | "MonitorRef" => Some(1),
                    "Fn" | TUPLE_TYPE => None,
                    _ if builtin_type(name) => Some(0),
                    _ => return Err(format!("unknown type {name} in alias {}", active.last().unwrap())),
                }
            };
            if expected.is_some_and(|n| n != arguments.len()) {
                return Err(format!("type {name} expects {} type arguments", expected.unwrap()));
            }
            if name == "Fn" && arguments.is_empty() {
                return Err("type Fn requires a return type argument".into());
            }
        }
        Ok(Type { name: ty.name.clone(), arguments })
    }

    fn bound(&self, value: &mut String, scope: &[String]) -> Result<(), String> {
        let mut bounds = bounds::parse(value)?;
        for item in &mut bounds {
            self.parameters(&mut item.equalities, scope)?;
        }
        *value = bounds::format(&bounds);
        Ok(())
    }

    fn constraints(&self, bounds: &mut [Option<String>], predicates: &mut [WherePredicate],
        scope: &[String]) -> Result<(), String> {
        for bound in bounds.iter_mut().flatten() { self.bound(bound, scope)?; }
        for predicate in predicates {
            predicate.ty = self.ty(&predicate.ty, scope)?;
            self.bound(&mut predicate.bound, scope)?;
        }
        Ok(())
    }

    fn parameters(&self, parameters: &mut [Parameter], scope: &[String]) -> Result<(), String> {
        for parameter in parameters { parameter.ty = self.ty(&parameter.ty, scope)?; }
        Ok(())
    }

    fn function(&self, function: &mut Function, outer: &[String]) -> Result<(), String> {
        let scope = [outer, &function.type_params].concat();
        self.constraints(&mut function.type_bounds, &mut function.where_clause, &scope)?;
        self.parameters(&mut function.params, &scope)?;
        if let Some(output) = &mut function.output { *output = self.ty(output, &scope)?; }
        self.body(&mut function.body, &scope)
    }

    fn body(&self, body: &mut [Statement], scope: &[String]) -> Result<(), String> {
        for statement in body {
            match statement {
                Statement::Let { ty, value, .. } => {
                    if let Some(ty) = ty { *ty = self.ty(ty, scope)?; }
                    self.expr(value, scope)?;
                }
                Statement::Expr(value) | Statement::Return(Some(value)) => self.expr(value, scope)?,
                Statement::Block(body) => self.body(body, scope)?,
                Statement::While { condition, body } | Statement::For { iterable: condition, body, .. } => {
                    self.expr(condition, scope)?;
                    self.body(body, scope)?;
                }
                Statement::If { condition, then_body, else_body } => {
                    self.expr(condition, scope)?;
                    self.body(then_body, scope)?;
                    self.body(else_body, scope)?;
                }
                Statement::Match { scrutinee, arms } => self.arms(scrutinee, arms, scope)?,
                Statement::Return(None) | Statement::Break | Statement::Continue => {}
            }
        }
        Ok(())
    }

    fn arms(&self, scrutinee: &mut Expr, arms: &mut [MatchArm], scope: &[String]) -> Result<(), String> {
        self.expr(scrutinee, scope)?;
        for arm in arms { self.body(&mut arm.body, scope)?; }
        Ok(())
    }

    fn expr(&self, expr: &mut Expr, scope: &[String]) -> Result<(), String> {
        match expr {
            Expr::Case { scrutinee, arms } => self.arms(scrutinee, arms, scope)?,
            Expr::Try(t) => {
                self.body(&mut t.body, scope)?;
                if let Some((_, matcher)) = &mut t.of_matcher {
                    self.expr(matcher, scope)?;
                }
                if let Some((_, _, matcher)) = &mut t.catch_matcher {
                    self.expr(matcher, scope)?;
                }
                self.body(&mut t.after_body, scope)?;
            }
            Expr::Typed { ty, expression } => {
                *ty = self.ty(ty, scope)?;
                self.expr(expression, scope)?;
            }
            Expr::Unary { operand, .. } | Expr::Group(operand) | Expr::Field { base: operand, .. } =>
                self.expr(operand, scope)?,
            Expr::Binary { left, right, .. } | Expr::Index { base: left, index: right } => {
                self.expr(left, scope)?;
                self.expr(right, scope)?;
            }
            Expr::Slice { base, start, end } => {
                self.expr(base, scope)?;
                for bound in start.iter_mut().chain(end) { self.expr(bound, scope)?; }
            }
            Expr::Call { callee, arguments } => {
                self.expr(callee, scope)?;
                for arg in arguments { self.expr(arg, scope)?; }
            }
            Expr::Array(values) => for value in values { self.expr(value, scope)?; },
            Expr::Record { fields, .. } => for (_, value) in fields { self.expr(value, scope)?; },
            Expr::MapLiteral(_) | Expr::BinaryLiteral(_) | Expr::Comprehension { .. } => {
                *expr = comprehension::map_children(expr, &mut |child| {
                    let mut child = child.clone();
                    self.expr(&mut child, scope)?;
                    Ok::<_, String>(child)
                }).expect("comprehension or literal")?;
            }
            Expr::Integer(_) | Expr::UnsignedInteger(_) | Expr::WideInteger(_) | Expr::Float(_) |
            Expr::Boolean(_) | Expr::String(_) | Expr::Atom(_) | Expr::Char(_) | Expr::Variable(_) => {}
        }
        Ok(())
    }
}

/// Constant folding happens during parsing. Only aliases already in scope
/// in this source or Shell session can affect a constant annotation.
pub(super) fn constant_type<'a>(ty: &Type, aliases: impl Iterator<Item = &'a TypeAlias>)
    -> Result<Type, String> {
    let definitions: HashMap<_, _> = aliases.map(|alias| (alias.name.as_str(), alias)).collect();
    if definitions.is_empty() { return Ok(ty.clone()); }
    Aliases { definitions, nominal: None,resolved:Default::default(),cached_bytes:Default::default(),expanded_bytes:Default::default() }.ty(ty, &[])
}

/// Resolve all type occurrences after name resolution and erase aliases.
pub fn expand(program: &mut Program, selectors: &mut ReplySelectors) -> Result<(), String> {
    expand_with_nominal(program, selectors, &HashMap::new())
}

/// Resolve all type occurrences with additional pre-loaded nominal types (e.g. Shell snapshot).
pub fn expand_with_nominal(
    program: &mut Program,
    selectors: &mut ReplySelectors,
    external_nominal: &HashMap<String, usize>,
) -> Result<(), String> {
    super::call_lowering::finalize_calls(program)?;
    expand_after_calls_with_nominal(program, selectors, external_nominal)
}

pub(super) fn expand_after_calls(program: &mut Program, selectors: &mut ReplySelectors) -> Result<(), String> {
    expand_after_calls_with_nominal(program, selectors, &HashMap::new())
}

fn expand_after_calls_with_nominal(
    program: &mut Program,
    selectors: &mut ReplySelectors,
    external_nominal: &HashMap<String, usize>,
) -> Result<(), String> {
    ast_budget::validate_program(program).map_err(|e|e.message)?;
    if program.aliases.is_empty() { super::record_lowering::finalize_records(program)?;return super::lc_sugar_ext::finalize_defers(program); }
    let definitions = std::mem::take(&mut program.aliases);
    let mut nominal: HashMap<String, usize> = external_nominal.clone();
    for decl in &program.types {
        match decl {
            TypeDecl::Struct(decl) => nominal.insert(decl.name.clone(), decl.type_params.len()),
            TypeDecl::Enum(decl) => nominal.insert(decl.name.clone(), decl.type_params.len()),
        };
    }
    let names = program.items.iter().map(|item| match item {
        Item::Function(function) => constant_name(&function.name).unwrap_or(&function.name),
        Item::Actor(actor) => {
            nominal.insert(actor.name.clone(), actor.type_params.len());
            &actor.name
        }
    }).chain(program.traits.iter().map(|decl| decl.name.as_str())).collect::<HashSet<_>>();
    let mut aliases = Aliases { definitions: HashMap::new(),resolved:Default::default(),cached_bytes:Default::default(),expanded_bytes:Default::default(),
        nominal: Some(nominal.iter().map(|(name, arity)| (name.as_str(), *arity)).collect()) };
    for alias in &definitions {
        if names.contains(alias.name.as_str()) || nominal.contains_key(&alias.name) ||
            aliases.definitions.insert(&alias.name, alias).is_some() {
            return Err(format!("duplicate declaration {}", alias.name));
        }
    }
    for alias in &definitions {
        let parameters = alias.type_params.iter().map(|name|
            Type { name: name.clone(), arguments: vec![] }).collect::<Vec<_>>();
        let bindings = alias.type_params.iter().map(String::as_str).zip(&parameters).collect();
        let target = aliases.resolve(&alias.target, &bindings, &mut vec![&alias.name], 0, &mut 4096)?;
        if target.name == VOID_TYPE {
            return Err("type aliases name value types; use void directly for a function with no result".into());
        }
    }
    for decl in &mut program.types {
        match decl {
            TypeDecl::Struct(decl) => {
                aliases.constraints(&mut decl.type_bounds, &mut decl.where_clause, &decl.type_params)?;
                aliases.parameters(&mut decl.fields, &decl.type_params)?;
            }
            TypeDecl::Enum(decl) => {
                aliases.constraints(&mut decl.type_bounds, &mut decl.where_clause, &decl.type_params)?;
                for variant in &mut decl.variants {
                    if let Some(ty) = &mut variant.payload { *ty = aliases.ty(ty, &decl.type_params)?; }
                }
            }
        }
    }
    let self_scope = ["Self".to_owned()];
    for decl in &mut program.traits {
        aliases.constraints(std::slice::from_mut(&mut decl.supertraits), &mut decl.where_clause, &self_scope)?;
        for ty in &mut decl.associated_types {
            if let Some(bound) = &mut ty.bound { aliases.bound(bound, &self_scope)?; }
        }
        for method in &mut decl.methods { aliases.function(&mut method.function, &self_scope)?; }
    }
    for decl in &mut program.impls {
        decl.for_type = aliases.ty(&decl.for_type, &decl.type_params)?;
        let scope = [&decl.type_params, self_scope.as_slice()].concat();
        aliases.constraints(&mut decl.type_bounds, &mut decl.where_clause, &scope)?;
        aliases.parameters(&mut decl.associated_types, &scope)?;
        for method in &mut decl.methods { aliases.function(method, &scope)?; }
    }
    for item in &mut program.items {
        match item {
            Item::Function(function) => aliases.function(function, &[])?,
            Item::Actor(actor) => {
                let scope = &actor.type_params;
                aliases.constraints(&mut actor.type_bounds, &mut actor.where_clause, scope)?;
                aliases.parameters(&mut actor.params, scope)?;
                for field in &mut actor.state {
                    field.ty = aliases.ty(&field.ty, scope)?;
                    aliases.expr(&mut field.initial, scope)?;
                }
                for handler in &mut actor.handlers { aliases.function(handler, scope)?; }
                for upgrade in &mut actor.upgrades { aliases.body(&mut upgrade.body, scope)?; }
            }
        }
    }
    for selector in selectors.values_mut() { aliases.expr(selector, &[])?; }
    super::record_lowering::finalize_records(program)?;
    super::lc_sugar_ext::finalize_defers(program)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cached_alias_expansion_still_charges_byte_budget(){
        let resolver=Aliases{definitions:HashMap::new(),nominal:None,resolved:Default::default(),
            cached_bytes:Default::default(),expanded_bytes:Default::default()};
        let ty=Type{name:"i64".into(),arguments:vec![]};
        assert_eq!(resolver.ty(&ty,&[]).unwrap(),ty);
        resolver.expanded_bytes.set(ast_budget::MAX_AST_BYTES);
        assert!(resolver.ty(&ty,&[]).unwrap_err().contains("byte budget"));
    }


    #[test]
    fn aliases_expand_chains_and_respect_generic_scope() {
        let program = parse("
            type Id = u64.
            type Items<T> = Vec<T>.
            type Nested<T> = Items<Items<T>>.
            const VALUE: Id = 42.
            identity<Id>(value: Id): Id -> value.
            test(value: Nested<Id>): Id -> VALUE.
        ").unwrap();
        assert!(program.aliases.is_empty());
        let Item::Function(identity) = &program.items[1] else { panic!("expected function"); };
        assert_eq!(bounds::type_text(&identity.params[0].ty), "Id");
        let Item::Function(test) = &program.items[2] else { panic!("expected function"); };
        assert_eq!(bounds::type_text(&test.params[0].ty), "Vec<Vec<u64>>");
        assert_eq!(bounds::type_text(test.output.as_ref().unwrap()), "u64");
    }

    #[test]
    fn cyclic_wrong_arity_and_invalid_unused_aliases_are_rejected() {
        for (source, message) in [
            ("type A = A.", "cyclic type alias"),
            ("type A<T> = B<T>. type B<T> = Vec<A<T>>.", "cyclic type alias"),
            ("type Items<T> = Vec<T>. read(items: Items): u64 -> 0.", "expects 1 type arguments"),
            ("type Bad = Unknown.", "unknown type Unknown"),
            ("type Bad = Vec<u64, bool>.", "type Vec expects 1 type arguments"),
            ("type Bad = void.", "use void directly"),
            ("type Id = u64. struct Id { value: u64 }", "duplicate top-level declaration"),
        ] {
            let errors = parse(source).unwrap_err();
            assert!(errors.iter().any(|error| error.message.contains(message)), "{source}: {errors:?}");
        }
    }
}
