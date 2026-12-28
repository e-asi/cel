//! Async Shell segments with independent typed carried values across awaits.
//!
//! Await boundaries never create a source struct or impose its aggregate layout
//! limit. Every segment is an ordinary, verified synchronous session plan. The
//! driver receives evaluated arguments followed by live local snapshots, and
//! only the Shell entry's final segment publishes its retained bindings.
use std::collections::{BTreeMap, HashMap, HashSet};
use celc_parser::{self as ast, Expr, Item, Parameter, Statement, Type, TypeDecl};
use celc_mir::{nested, sum_layout::ValueShape};
use super::{Error, Result, fail};
#[path="session_control.rs"]
mod control_lower;

const PREFIX: &str = "__cel_async_session_";

fn check_await_target(callee: &str) -> Result<()> {
    if crate::builtins::is_io(callee) {
        return fail(format!("I/O operation {callee} requires the scheduled Shell backend"));
    }
    if crate::builtins::is_local_actor(callee) && !crate::shared::external(callee) {
        return fail("Actor operations require the scheduled Shell backend");
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Program {
    pub entry: String,
    pub functions: BTreeMap<String, Function>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Function {
    pub parameters: Vec<ValueShape>,
    pub result: Option<ValueShape>,
    pub segments: Vec<Segment>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment {
    pub plan: nested::session::Plan,
    pub exit: Exit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Exit {
    Match { targets:Vec<usize> },
    /// The segment returns unit and carries arguments first, then local values.
    Await {
        callee: String,
        arguments: Vec<ValueShape>,
        result: Option<ValueShape>,
        carry: Vec<ValueShape>,
        bind_result: bool,
        next: usize,
    },
    Jump { next: usize, carry: Vec<ValueShape> },
    Branch { yes: crate::control::Edge, no: crate::control::Edge, carry: Vec<ValueShape> },
    Complete,
}

impl Program {
    /// Verify even a caller-constructed graph before any execution takes place.
    pub fn verify(&self) -> Result<()> {
        if self.functions.is_empty() || !self.functions.contains_key(&self.entry) {
            return fail("async Shell program needs an entry function");
        }
        let mut segment_count = 0usize;
        let mut operation_count = 0usize;
        for (name, function) in &self.functions {
            if name.is_empty() || crate::builtins::is_builtin(name) || crate::builtins::is_local_actor(name) {
                return fail("async Shell function uses a reserved driver name");
            }
            if function.segments.is_empty() || function.segments.len() > crate::control::MAX_SEGMENTS {
                return fail(format!("async Shell function needs 1..={} segments", crate::control::MAX_SEGMENTS));
            }
            let mut completion_bindings = None;
            segment_count = segment_count.checked_add(function.segments.len()).ok_or_else(|| Error("async segment count overflow".into()))?;
            for shape in function.parameters.iter().chain(function.result.iter()) {
                shape.layout().map_err(|error| Error(error.0))?;
            }
            for (index, segment) in function.segments.iter().enumerate() {
                nested::session::verify(&segment.plan).map_err(|error| Error(error.0))?;
                let entry = segment.plan.functions.iter().find(|function| function.name == segment.plan.entry)
                    .ok_or_else(|| Error("async segment entry is missing".into()))?;
                if index == 0 && entry.signature.parameters != function.parameters {
                    return fail("async Shell entry parameter signature differs");
                }
                for body in &segment.plan.functions {
                    for block in &body.blocks {
                        operation_count = operation_count.checked_add(block.operations.len() + 1)
                            .ok_or_else(|| Error("async operation count overflow".into()))?;
                    }
                }
                match &segment.exit {
                    Exit::Match{targets}=>{
                        if !segment.plan.bindings.is_empty(){return fail("async match must not publish bindings");}
                        crate::control::matching::verify(entry.signature.result.as_ref(),targets,|target|segment_entry(function,target).ok().map(|entry|entry.signature.parameters.as_slice()))?;
                    },
                    Exit::Complete => {
                        if entry.signature.result != function.result {
                            return fail("async Shell completion signature differs");
                        }
                        if name != &self.entry && !segment.plan.bindings.is_empty() {
                            return fail("async helper cannot publish Shell bindings");
                        }
                        if completion_bindings.as_ref().is_some_and(|bindings| bindings != &segment.plan.bindings) {
                            return fail("async Shell completion binding signatures differ");
                        }
                        completion_bindings = Some(segment.plan.bindings.clone());
                    }
                    Exit::Await { callee, arguments, result, carry, bind_result, next } => {
                        if entry.signature.result.is_some() || *bind_result && result.is_none() {
                            return fail("async Shell await boundary/result signature differs");
                        }
                        if callee == &self.entry { return fail("async helpers cannot call the Shell entry"); }
                        if callee == crate::builtins::SLEEP_MS {
                            if arguments.as_slice() != [ValueShape::U64] || result.is_some() {
                                return fail("async Shell sleep requires a u64 argument and a void return");
                            }
                        } else if crate::shared::external(callee){
                            for shape in arguments.iter().chain(result.iter()){shape.layout().map_err(|e|Error(e.0))?;}
                        } else {
                            let target = self.functions.get(callee).ok_or_else(|| Error(format!("async Shell has no driver for {callee}")))?;
                            if &target.parameters != arguments || target.result.as_ref() != result.as_ref() {
                                return fail("async Shell call signature differs from its target");
                            }
                        }
                        if !segment.plan.bindings.iter().eq(arguments.iter().chain(carry)) {
                            return fail("async Shell carried values differ from await arguments/locals");
                        }
                        let next = function.segments.get(*next).ok_or_else(|| Error("async await is missing its resume segment".into()))?;
                        let next_entry = next.plan.functions.iter().find(|function| function.name == next.plan.entry)
                            .ok_or_else(|| Error("async resume entry is missing".into()))?;
                        let mut expected = carry.clone();
                        if *bind_result { expected.push(result.clone().expect("validated non-unit result")); }
                        if next_entry.signature.parameters != expected {
                            return fail("async Shell resume parameter signature differs");
                        }
                    }
                    Exit::Jump { next, carry } => {
                        if entry.signature.result.is_some() || &segment.plan.bindings != carry {
                            return fail("async Shell jump boundary signature differs");
                        }
                        let target = segment_entry(function, *next)?;
                        if &target.signature.parameters != carry { return fail("async Shell jump target signature differs"); }
                    }
                    Exit::Branch { yes, no, carry } => {
                        if entry.signature.result != Some(ValueShape::Bool) || &segment.plan.bindings != carry {
                            return fail("async Shell branch boundary signature differs");
                        }
                        for edge in [yes, no] { crate::control::verify_edge(edge, carry, &segment_entry(function, edge.target)?.signature.parameters)?; }
                    }
                }
            }
        }
        let _ = (segment_count, operation_count);
        Ok(())
    }
}
fn segment_entry(function: &Function, index: usize) -> Result<&nested::Function> {
    let segment = function.segments.get(index).ok_or_else(|| Error("async Shell control target out of range".into()))?;
    segment.plan.functions.iter().find(|function| function.name == segment.plan.entry).ok_or_else(|| Error("async segment entry is missing".into()))
}

fn shape(ty: &Type, types: &[TypeDecl]) -> Result<ValueShape> {
    ValueShape::parse_with_defs(ty, types).map_err(|error| Error(error.0))
}

fn clone_expr(value: Expr) -> Expr {
    Expr::Call { callee: Box::new(Expr::Variable("clone".into())), arguments: vec![value] }
}

fn bare(expr: &Expr) -> &Expr {
    if let Expr::Group(inner) = expr { bare(inner) } else { expr }
}

fn await_call(expr: &Expr) -> Result<Option<(String, Vec<Expr>)>> {
    let Expr::Unary { operator, operand } = bare(expr) else { return Ok(None); };
    if operator != "await" { return Ok(None); }
    let Expr::Call { callee, arguments } = bare(operand) else { return fail("Shell await requires a named call"); };
    let Expr::Variable(name) = bare(callee) else { return fail("Shell await requires a named call"); };
    if arguments.iter().any(has_await) { return fail("nested await is not supported by Shell frames"); }
    Ok(Some((name.clone(), arguments.clone())))
}

fn has_await(expr: &Expr) -> bool {
    match expr {
        Expr::Case { .. } | Expr::Try(_) => crate::control::has_await(expr),
        Expr::Unary { operator, operand } => operator == "await" || has_await(operand),
        Expr::Group(value) | Expr::Field { base: value, .. } => has_await(value),
        Expr::Binary { left, right, .. } => has_await(left) || has_await(right),
        Expr::Call { callee, arguments } => has_await(callee) || arguments.iter().any(has_await),
        Expr::Record { fields, .. } => fields.iter().any(|(_, value)| has_await(value)),
        Expr::Array(values) => values.iter().any(has_await),
        Expr::Index { base, index } => has_await(base) || has_await(index),
        Expr::Slice { base, start, end } => has_await(base) || start.iter().chain(end).any(|value| has_await(value)),
        Expr::MapLiteral(_) | Expr::BinaryLiteral(_) | Expr::Comprehension { .. } => ast::comprehension::children(expr).into_iter().any(has_await),
        _ => false,
    }
}

fn statement_has_await(statement: &Statement) -> bool {
    match statement {
        Statement::Let { value, .. } | Statement::Expr(value) => has_await(value),
        Statement::Return(value) => value.as_ref().is_some_and(has_await),
        Statement::Block(body) => body.iter().any(statement_has_await),
        Statement::If { condition, then_body, else_body } => has_await(condition) || then_body.iter().chain(else_body).any(statement_has_await),
        Statement::While { condition, body } => has_await(condition) || body.iter().any(statement_has_await),
        Statement::For { iterable, body, .. } => has_await(iterable) || body.iter().any(statement_has_await),
        Statement::Match { scrutinee, arms } => has_await(scrutinee) || arms.iter().any(|arm| arm.body.iter().any(statement_has_await)),
        Statement::Break | Statement::Continue => false,
    }
}

fn has_return(statement: &Statement) -> bool { crate::control::returns(statement) }

// Conservative source liveness. Names in nested scopes may retain an extra
// outer value, but a value with no later reference need not cross an await.
// This permits an Owned argument to move into a callee when its caller is done
// with it. The Shell's generated final capture reads retain its saved bindings.
fn expression_names(expr: &Expr, names: &mut HashSet<String>) {
    match expr {
        Expr::Case { scrutinee, arms } => {
            expression_names(scrutinee, names);
            for arm in arms { for statement in &arm.body { statement_names(statement, names); } }
        }
        Expr::Try(t) => {
            for st in &t.body { statement_names(st, names); }
            if let Some((_, of_e)) = &t.of_matcher { expression_names(of_e, names); }
            if let Some((_, _, catch_e)) = &t.catch_matcher { expression_names(catch_e, names); }
            for st in &t.after_body { statement_names(st, names); }
        }
        Expr::Variable(name) => { names.insert(name.clone()); }
        Expr::Unary { operand, .. } | Expr::Group(operand) | Expr::Field { base: operand, .. } => expression_names(operand, names),
        Expr::Binary { left, right, .. } | Expr::Index { base: left, index: right } => {
            expression_names(left, names); expression_names(right, names);
        }
        Expr::Call { callee, arguments } => {
            expression_names(callee, names);
            for value in arguments { expression_names(value, names); }
        }
        Expr::Record { fields, .. } => for (_, value) in fields { expression_names(value, names); },
        Expr::Array(values) => for value in values { expression_names(value, names); },
        Expr::Slice { base, start, end } => {
            expression_names(base, names);
            for value in start.iter().chain(end) { expression_names(value, names); }
        }
        Expr::MapLiteral(_) | Expr::BinaryLiteral(_) | Expr::Comprehension { .. } => {
            for value in ast::comprehension::children(expr) { expression_names(value, names); }
        }
        _ => {},
    }
}

fn statement_names(statement: &Statement, names: &mut HashSet<String>) {
    match statement {
        Statement::Let { value, .. } | Statement::Expr(value) => expression_names(value, names),
        Statement::Return(value) => if let Some(value) = value { expression_names(value, names); },
        Statement::Block(body) => for statement in body { statement_names(statement, names); },
        Statement::If { condition, then_body, else_body } => {
            expression_names(condition, names);
            for statement in then_body.iter().chain(else_body) { statement_names(statement, names); }
        }
        Statement::While { condition, body } => {
            expression_names(condition, names);
            for statement in body { statement_names(statement, names); }
        }
        Statement::For { iterable, body, .. } => {
            expression_names(iterable, names);
            for statement in body { statement_names(statement, names); }
        }
        Statement::Match { scrutinee, arms } => {
            expression_names(scrutinee, names);
            for arm in arms { for statement in &arm.body { statement_names(statement, names); } }
        }
        Statement::Break | Statement::Continue => {},
    }
}

fn compile_segment(types: &[TypeDecl], params: Vec<Parameter>, output: Option<Type>, body: Vec<Statement>,
    index: usize, helpers: &[ast::Function], retained: &[Parameter]) -> Result<nested::session::Plan> {
    let function = ast::Function { name: format!("{PREFIX}segment{index}"), type_params: Vec::new(), type_bounds: Vec::new(),where_clause:vec![],
        is_async: false, public: false, message_id: None, params, output, body };
    let name = function.name.clone();
    let mut items = vec![Item::Function(function)];
    items.extend(helpers.iter().cloned().map(Item::Function));
    let program = ast::Program {aliases:Vec::new(),traits:Vec::new(),impls:Vec::new(), module: None, imports: Vec::new(), types: types.to_vec(), items, spans: Default::default() };
    // These checks include generated reads of carried Owned values. A value
    // consumed by an await argument cannot silently survive in its snapshot.
    let mut diagnostics = celc_hir::check_dynamic(&program).into_iter().map(|error| error.message).collect::<Vec<_>>();
    diagnostics.extend(celc_effects::check(&program).into_iter().map(|error| error.message));
    diagnostics.extend(celc_ownership::check(&program).into_iter().map(|error| error.message));
    if !diagnostics.is_empty() { return fail(format!("async Shell segment {index}: {}", diagnostics.join("; "))); }
    nested::session::lower_carried(&program, &name, retained).map_err(|error| Error(format!("async Shell segment {index}: {}", error.0)))
}

fn lower_function(program: &ast::Program, source: &ast::Function, retained: &[Parameter]) -> Result<Function> {
    let inferred = celc_hir::infer_async_locals(program, &source.name)
        .map_err(|errors| Error(errors.into_iter().map(|error| error.message).collect::<Vec<_>>().join("; ")))?;
    let source = &inferred;
    let functions = program.items.iter().filter_map(|item| match item {
        Item::Function(function) => Some((function.name.as_str(), function)), _ => None,
    }).collect::<HashMap<_, _>>();
    let parameters = source.params.iter().map(|parameter| shape(&parameter.ty, &program.types)).collect::<Result<Vec<_>>>()?;
    let result = source.output.as_ref().map(|ty| shape(ty, &program.types)).transpose()?;
    let helpers = celc_mir::helpers::reachable(program, std::slice::from_ref(source)).map_err(|error| Error(error.message))?;
    if crate::control::needed(source) { return control_lower::lower(program, source, retained, parameters, result, &helpers); }
    let mut names = source.params.iter().map(|parameter| parameter.name.clone()).collect::<HashSet<_>>();
    let mut visible = source.params.clone();
    let mut params = visible.clone();
    let mut body = Vec::new();
    let mut segments = Vec::new();
    for (statement_index, statement) in source.body.iter().enumerate() {
        let (call, binding, return_await) = match statement {
            Statement::Let { name, ty, value } => {
                let call = await_call(value)?;
                let declared = ty.clone().ok_or_else(|| Error("async Shell local type was not inferred".into()))?;
                (call, Some(Parameter { name: name.clone(), ty: declared }), false)
            }
            Statement::Expr(value) => (await_call(value)?, None, false),
            Statement::Return(Some(value)) => {
                let call = await_call(value)?;
                let binding = if call.is_some() { source.output.clone().map(|ty| Parameter { name: format!("{PREFIX}reply"), ty }) } else { None };
                (call, binding, true)
            }
            _ => (None, None, false),
        };
        let Some((callee, args)) = call else {
            if statement_has_await(statement) { return fail("Shell await is only allowed as a top-level let, expression or return"); }
            if let Statement::Let { name, ty: Some(ty), .. } = statement {
                if name != "_" {
                    if !names.insert(name.clone()) { return fail("async Shell local shadows an existing binding"); }
                    visible.push(Parameter { name: name.clone(), ty: ty.clone() });
                }
            }
            body.push(statement.clone());
            continue;
        };
        if body.iter().any(has_return) { return fail("early return before a later await is not supported by Shell frames"); }
        check_await_target(&callee)?;
        let target = functions.get(callee.as_str()).copied().ok_or_else(|| Error(format!("Shell await needs a declared signature for {callee}")))?;
        if !target.is_async || !target.type_params.is_empty() || target.params.len() != args.len() {
            return fail("Shell await requires a concrete matching async callee signature");
        }
        let awaited = target.output.as_ref().map(|ty| shape(ty, &program.types)).transpose()?;
        if let Some(binding) = &binding {
            if awaited.as_ref() != Some(&shape(&binding.ty, &program.types)?) { return fail(format!("Shell {} await {callee} result annotation {:?} differs from callee result {awaited:?}",source.name,shape(&binding.ty,&program.types)?)); }
            if binding.name != "_" && !names.insert(binding.name.clone()) { return fail("async Shell await local shadows an existing binding"); }
        } else if return_await && source.output.is_some() {
            return fail("Shell return await result must match the function result");
        }
        let mut needed = retained.iter().map(|parameter| parameter.name.clone()).collect::<HashSet<_>>();
        for statement in &source.body[statement_index + 1..] { statement_names(statement, &mut needed); }
        visible.retain(|parameter| needed.contains(&parameter.name));
        let mut carried = Vec::new();
        for (index, (value, parameter)) in args.iter().zip(&target.params).enumerate() {
            let name = format!("{PREFIX}argument{index}");
            body.push(Statement::Let { name: name.clone(), ty: Some(parameter.ty.clone()), value: value.clone() });
            carried.push(Parameter { name, ty: parameter.ty.clone() });
        }
        for (index, parameter) in visible.iter().enumerate() {
            let name = format!("{PREFIX}carry{index}");
            body.push(Statement::Let { name: name.clone(), ty: Some(parameter.ty.clone()), value: clone_expr(Expr::Variable(parameter.name.clone())) });
            carried.push(Parameter { name, ty: parameter.ty.clone() });
        }
        body.push(Statement::Return(None));
        let plan = compile_segment(&program.types, params, None, std::mem::take(&mut body), segments.len(), &helpers, &carried)?;
        let arguments = target.params.iter().map(|parameter| shape(&parameter.ty, &program.types)).collect::<Result<Vec<_>>>()?;
        let carry = visible.iter().map(|parameter| shape(&parameter.ty, &program.types)).collect::<Result<Vec<_>>>()?;
        let bind_result = binding.as_ref().is_some_and(|binding| binding.name != "_");
        let next = segments.len() + 1;
        segments.push(Segment { plan, exit: Exit::Await { callee, arguments, result: awaited, carry, bind_result, next } });
        if let Some(binding) = binding.filter(|binding| binding.name != "_") { visible.push(binding); }
        params = visible.clone();
        if return_await { body.push(Statement::Return(source.output.as_ref().map(|_| Expr::Variable(format!("{PREFIX}reply"))))); }
    }
    let plan = compile_segment(&program.types, params, source.output.clone(), body, segments.len(), &helpers, retained)?;
    segments.push(Segment { plan, exit: Exit::Complete });
    Ok(Function { parameters, result, segments })
}

/// Lower an already linked, specialized AST. Entry bindings name the generated
/// final locals, with explicit ownership reads inserted by the Shell frontend.
/// All concrete async bodies are checked, including currently uncalled helpers.
pub fn lower(program: &ast::Program, entry: &str, bindings: &[Parameter]) -> Result<Program> {
    if !program.imports.is_empty() { return fail("link async Shell imports before lowering"); }
    if program.items.iter().any(|item| match item {
        Item::Actor(_) => true,
        Item::Function(function) => !function.type_params.is_empty() || function.name.starts_with(PREFIX),
    }) { return fail("async Shell requires concrete functions and no Actor or reserved definitions"); }
    if program.types.iter().any(|declaration| match declaration {
        TypeDecl::Struct(declaration) => declaration.name.starts_with(PREFIX),
        TypeDecl::Enum(declaration) => declaration.name.starts_with(PREFIX),
    }) { return fail("reserved async Shell type name"); }
    let typed = crate::builtins::inject(program)?;
    let mut diagnostics = celc_hir::check_owned_async_vm(&typed).into_iter().map(|error| error.message).collect::<Vec<_>>();
    diagnostics.extend(celc_effects::check_owned_async_vm(&typed).into_iter().map(|error| error.message));
    diagnostics.extend(celc_ownership::check(&typed).into_iter().map(|error| error.message));
    if !diagnostics.is_empty() { return fail(diagnostics.join("; ")); }
    // Definition/reload checking must also cover unused synchronous functions,
    // not only helpers selected by one segment's reachable call graph.
    let synchronous = program.items.iter().filter(|item| matches!(item, Item::Function(function) if !function.is_async))
        .cloned().collect::<Vec<_>>();
    if !synchronous.is_empty() {
        nested::lower(&ast::Program {aliases:Vec::new(),traits:Vec::new(),impls:Vec::new(), module: None, imports: Vec::new(), types: program.types.clone(), items: synchronous, spans: program.spans.clone() })
            .map_err(|error| Error(format!("async Shell synchronous helper: {}", error.0)))?;
    }
    let mut functions = BTreeMap::new();
    for item in &program.items {
        let Item::Function(function) = item else { unreachable!("validated ordinary functions"); };
        if !function.is_async||crate::shared::external(&function.name) { continue; }
        let retained = if function.name == entry { bindings } else { &[] };
        let lowered = lower_function(&typed, function, retained)?;
        if functions.insert(function.name.clone(), lowered).is_some() { return fail("duplicate async Shell function"); }
    }
    let program = Program { entry: entry.into(), functions };
    program.verify()?;
    Ok(program)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compile(source: &str, retained: &[&str]) -> Result<Program> {
        let ast = celc_parser::parse(source).unwrap();
        let entry = ast.items.iter().find_map(|item| match item {
            Item::Function(function) if function.name == "entry" => Some(function), _ => None,
        }).unwrap();
        let bindings = retained.iter().map(|name| entry.params.iter().find(|parameter| &parameter.name == name).unwrap().clone()).collect::<Vec<_>>();
        lower(&ast, "entry", &bindings)
    }

    #[test]
    fn sixty_four_retained_values_plus_timer_argument_have_no_aggregate_limit() {
        let parameters = (0..64).map(|index| format!("v{index}:i64")).collect::<Vec<_>>().join(",");
        let names = (0..64).map(|index| format!("v{index}")).collect::<Vec<_>>();
        let plan = compile(&format!("async entry({parameters}) -> await std::time::sleep_ms(0)."),
            &names.iter().map(String::as_str).collect::<Vec<_>>()).unwrap();
        let entry = &plan.functions["entry"];
        assert_eq!(entry.segments[0].plan.bindings.len(), 65);
        assert_eq!(entry.segments[1].plan.bindings.len(), 64);
        let Exit::Await { carry, arguments, .. } = &entry.segments[0].exit else { panic!("await expected"); };
        assert_eq!(carry.len(), 64);
        assert_eq!(arguments, &[ValueShape::U64]);
        plan.verify().unwrap();
    }

    #[test]
    fn full_array_and_slice_survive_await_without_synthetic_struct() {
        let plan = compile("async entry(array:[i64;32],slice:[i64]) -> await std::time::sleep_ms(0) .", &["array", "slice"]).unwrap();
        let entry = &plan.functions["entry"];
        assert_eq!(entry.segments[0].plan.bindings.len(), 3);
        assert!(entry.segments[0].plan.bindings[1].layout().unwrap().size >= 256);
        assert_eq!(entry.segments[0].plan.bindings[2].layout().unwrap().size, 8);
        plan.verify().unwrap();
    }

    #[test]
    fn consumed_dead_owned_parameter_is_not_carried_back_from_helper() {
        let plan = compile("async echo(value:String):String -> value . async entry(value:String):String -> return await echo(value) .", &[]).unwrap();
        let Exit::Await { carry, arguments, bind_result, .. } = &plan.functions["entry"].segments[0].exit else { panic!("await expected"); };
        assert!(carry.is_empty());
        assert_eq!(arguments, &[ValueShape::HeapText]);
        assert!(*bind_result);
        assert!(plan.functions["echo"].segments[0].plan.bindings.is_empty());
    }

    #[test]
    fn retained_owned_parameter_cannot_be_consumed_by_await() {
        assert!(compile("async echo(value:String):String -> value . async entry(value:String):String -> return await echo(value) .", &["value"]).is_err());
    }

    #[test]
    fn rejects_invalid_expression_match_await_and_unavailable_driver_even_when_unused() {
        for source in [
            "async get():bool -> true . async entry():i64 -> return 1+await get() .",
            "async entry(flag:bool) -> case flag of true -> begin await std::time::sleep_ms(0) end end .",
            "async unused() -> await std::fs::read_text(\"path\",1) . async entry() -> {}.",
            "async entry() -> await entry() .",
        ] { assert!(compile(source, &[]).is_err(), "{source}"); }
    }

    #[test]
    fn rejects_mutated_boundary_signature_and_helper_binding_publication() {
        let valid = compile("async helper():i64 -> 1 . async entry(value:i64):i64 -> result:i64=await helper(), return value+result .", &["value"]).unwrap();
        let mut wrong_carry = valid.clone();
        let Exit::Await { carry, .. } = &mut wrong_carry.functions.get_mut("entry").unwrap().segments[0].exit else { panic!("await expected"); };
        carry.clear();
        assert!(wrong_carry.verify().is_err());
        let mut wrong_target = valid.clone();
        let Exit::Await { callee, .. } = &mut wrong_target.functions.get_mut("entry").unwrap().segments[0].exit else { panic!("await expected"); };
        *callee = crate::builtins::SLEEP_MS.into();
        assert!(wrong_target.verify().is_err());
        let mut publishes = valid;
        publishes.entry = "helper".into();
        assert!(publishes.verify().is_err());
    }

    #[test]
    fn inferred_helper_locals_have_the_same_plan_as_explicit_locals() {
        let source = r#"
            struct Item { label:String }
            async next(value:u64):u64 -> value+1 .
            async helper(value:u64):u64 ->
                label=Item{label:"retained"},
                result=await next(value),
                print(label.label),
                return result
            .
            async entry(saved:u64):u64 ->
                result=await helper(saved),
                return result
            .
        "#;
        let explicit = source.replace("label=", "label:Item=")
            .replace("result=", "result:u64=");
        let inferred = compile(source, &["saved"]).unwrap();
        assert_eq!(inferred, compile(&explicit, &["saved"]).unwrap());
        assert!(compile(&source.replace("result=", "result:bool="), &["saved"]).is_err());
    }
}
