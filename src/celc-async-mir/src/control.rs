//! Shared lexical async CFG. Backends choose their own carried-value protocol.
//! No source continuation is duplicated, and loop back edges do not grow the
//! async call stack. Whole-source HIR/effect/ownership checks precede this pass.
use std::collections::{HashMap, HashSet};
use celc_parser::{self as ast, Expr, Item, Parameter, Statement, Type};
use super::{Error, Result, fail};
#[path = "control_inputs.rs"]
mod inputs;
#[path="expression_hints.rs"]pub(crate) mod hints;
#[path="control_propagation.rs"]mod propagation;
#[path="expression_places.rs"]mod places;
#[path="control_match.rs"]
pub(crate) mod matching;

pub const MAX_SEGMENTS: usize = 65_536;
const PREFIX: &str = "__cel_async_control_";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edge { pub target: usize, pub slots: Vec<usize> }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AwaitFault {
    pub target: usize,
    pub slots: Vec<usize>,
    pub has_trace: bool,
}

#[derive(Clone)]
struct AwaitFaultEnd {
    target: usize,
    cls_name: String,
    rsn_name: String,
    trace_name: Option<String>,
}

pub(crate) struct Segment {
    pub parameters: Vec<Parameter>, pub body: Vec<Statement>, pub exit: Exit,
}
pub(crate) enum Exit {
    Match { scrutinee:Expr, arms:Vec<MatchTarget> },
    Complete,
    Await { callee: String, arguments: Vec<(Parameter, Expr)>, result: Option<Type>,
        carry: Vec<Parameter>, bind_result: bool, next: usize,
        normal_slots: Option<Vec<usize>>, fault: Option<AwaitFault> },
    Jump { next: usize, carry: Vec<Parameter> },
    Branch { condition: Expr, yes: Edge, no: Edge, carry: Vec<Parameter> },
}
enum End {
    Match { scrutinee:Expr, arms:Vec<(ast::Pattern,usize)> },
    Complete,
    Await { callee: String, arguments: Vec<(Parameter, Expr)>, result: Option<Type>,
        binding: Option<Parameter>, next: usize, fault: Option<AwaitFaultEnd> },
    Jump(usize), Branch { condition: Expr, yes: usize, no: usize },
}
struct Node { parameters: Vec<Parameter>, available: Vec<Parameter>, body: Vec<Statement>, end: End }
pub(crate) struct MatchTarget{pub pattern:ast::Pattern,pub target:usize,pub parameters:Vec<Parameter>}
impl End {
    fn targets(&self) -> Vec<usize> { match self {
        Self::Complete => vec![],
        Self::Await { next, fault, .. } => {
            let mut v = vec![*next];
            if let Some(f) = fault { v.push(f.target); }
            v
        }
        Self::Jump(next) => vec![*next],
        Self::Branch { yes, no, .. } => vec![*yes, *no],
        Self::Match{arms,..}=>arms.iter().map(|(_,target)|*target).collect(),
    } }
    fn remap(&mut self, map: &[usize]) { match self {
        Self::Complete => {},
        Self::Await { next, fault, .. } => {
            *next = map[*next];
            if let Some(f) = fault { f.target = map[f.target]; }
        }
        Self::Jump(next) => *next = map[*next],
        Self::Branch { yes, no, .. } => { *yes = map[*yes]; *no = map[*no]; },
        Self::Match{arms,..}=>for(_,target)in arms{*target=map[*target];},
    } }
}
/// Syntax-only suspension detection, shared with Actor return rewriting.
pub fn has_await(expr: &Expr) -> bool {
    match expr {
        Expr::Case { scrutinee, arms } => has_await(scrutinee) || arms.iter().any(|arm| arm.body.iter().any(statement_await)),
        Expr::Try(t) => t.body.iter().any(statement_await)
            || t.of_matcher.as_ref().is_some_and(|(_, e)| has_await(e))
            || t.catch_matcher.as_ref().is_some_and(|(_, _, e)| has_await(e))
            || t.after_body.iter().any(statement_await),
        Expr::Unary { operator, operand } => operator == "await" || has_await(operand),
        _ => children(expr).into_iter().any(has_await),
    }
}
fn children(expr: &Expr) -> Vec<&Expr> {
    match expr {
        Expr::Unary { operand, .. } | Expr::Group(operand) | Expr::Field { base: operand, .. }
        | Expr::Typed { expression: operand, .. } => vec![operand],
        Expr::Binary { left, right, .. } | Expr::Index { base: left, index: right } => vec![left, right],
        Expr::Call { callee, arguments } => std::iter::once(callee.as_ref()).chain(arguments).collect(),
        Expr::Record { fields, .. } => fields.iter().map(|(_, value)| value).collect(),
        Expr::Array(values) => values.iter().collect(),
        Expr::Slice { base, start, end } => std::iter::once(base.as_ref()).chain(start.iter().chain(end).map(Box::as_ref)).collect(),
        Expr::MapLiteral(_) | Expr::BinaryLiteral(_) | Expr::Comprehension { .. } => ast::comprehension::children(expr),
        _ => vec![],
    }
}
fn bodies(statement: &Statement) -> Vec<&Statement> {
    match statement {
        Statement::Block(body) | Statement::While { body, .. } | Statement::For { body, .. } => body.iter().collect(),
        Statement::If { then_body, else_body, .. } => then_body.iter().chain(else_body).collect(),
        Statement::Match { arms, .. } => arms.iter().flat_map(|arm| &arm.body).collect(),
        _ => vec![],
    }
}
fn expressions(statement: &Statement) -> Vec<&Expr> {
    match statement {
        Statement::Let { value, .. } | Statement::Expr(value) => vec![value],
        Statement::Return(value) => value.iter().collect(),
        Statement::If { condition, .. } | Statement::While { condition, .. } => vec![condition],
        Statement::For { iterable, .. } => vec![iterable], Statement::Match { scrutinee, .. } => vec![scrutinee],
        _ => vec![],
    }
}
pub fn statement_await(statement: &Statement) -> bool {
    expressions(statement).into_iter().any(has_await) || bodies(statement).into_iter().any(statement_await)
}
pub(crate) fn returns(statement: &Statement) -> bool {
    matches!(statement, Statement::Return(_))
        || expressions(statement).into_iter().any(expr_has_return)
        || bodies(statement).into_iter().any(returns)
}
fn rewrite_sync_loop_returns(body: &[Statement], early: &str) -> Option<Vec<Statement>> {
    let mut out = Vec::with_capacity(body.len());
    for stmt in body {
        // Conservatively bail out if any expression embeds a Case containing a Return.
        if expressions(stmt).into_iter().any(expr_has_return) {
            return None;
        }
        match stmt {
            Statement::While { .. } | Statement::For { .. } => {
                // Keep nested loops out of the single-break rewrite if they contain returns.
                if returns(stmt) { return None; }
                out.push(stmt.clone());
            }
            Statement::Return(Some(expr)) => {
                out.push(Statement::Expr(Expr::Binary {
                    operator: "=".into(),
                    left: Box::new(Expr::Variable(early.into())),
                    right: Box::new(Expr::Call {
                        callee: Box::new(Expr::Variable("Some".into())),
                        arguments: vec![expr.clone()],
                    }),
                }));
                out.push(Statement::Break);
            }
            Statement::Return(None) => return None,
            Statement::Block(inner) => out.push(Statement::Block(rewrite_sync_loop_returns(inner, early)?)),
            Statement::If { condition, then_body, else_body } => out.push(Statement::If {
                condition: condition.clone(),
                then_body: rewrite_sync_loop_returns(then_body, early)?,
                else_body: rewrite_sync_loop_returns(else_body, early)?,
            }),
            Statement::Match { scrutinee, arms } => {
                let mut new_arms = Vec::with_capacity(arms.len());
                for arm in arms {
                    new_arms.push(ast::MatchArm {
                        pattern: arm.pattern.clone(),
                        body: rewrite_sync_loop_returns(&arm.body, early)?,
                    });
                }
                out.push(Statement::Match { scrutinee: scrutinee.clone(), arms: new_arms });
            }
            _ => out.push(stmt.clone()),
        }
    }
    Some(out)
}
// A terminal Err arm may suspend during cleanup. Leave the match and success
// work in the loop and pass the error to the cleanup segment after breaking.
struct LoopError<'a> {
    outer: &'a [Parameter],
    types: &'a [ast::TypeDecl],
    early: &'a str,
    locals: Vec<Parameter>,
    exit: Option<(Parameter, Vec<Statement>)>,
}
impl LoopError<'_> {
    fn rewrite(&mut self, body: &mut [Statement]) -> Option<()> {
        let depth = self.locals.len();
        for statement in body {
            if let Statement::Let { name, ty: Some(ty), .. } = statement {
                self.locals.push(Parameter { name: name.clone(), ty: ty.clone() });
            }
            if !statement_await(statement) { continue; }
            match statement {
                Statement::Block(body) => self.rewrite(body)?,
                Statement::Match { scrutinee, arms } => self.outline_arm(scrutinee, arms)?,
                _ => return None,
            }
        }
        self.locals.truncate(depth);
        Some(())
    }

    fn outline_arm(&mut self, scrutinee: &Expr, arms: &mut [ast::MatchArm]) -> Option<()> {
        if self.exit.is_some() { return None; }
        let Expr::Variable(input) = bare(scrutinee) else { return None; };
        let ty = &self.locals.iter().rev().chain(self.outer.iter().rev()).find(|local| local.name == *input)?.ty;
        if ty.name != "Result" || arms.len() != 2 { return None; }
        let arm = arms.iter_mut().find(|arm|
            matches!(&arm.pattern, ast::Pattern::Variant { name, .. } if name == "Err"))?;
        let error = matching::binding(ty, &arm.pattern, self.types).ok()??;
        if self.outer.iter().any(|local| local.name == error.name) { return None; }
        let (Statement::Return(_), cleanup) = arm.body.split_last()? else { return None; };
        if cleanup.iter().any(|statement| escapes(statement, 0)) || ast::block_has_return(cleanup) {
            return None;
        }
        let mut used = HashSet::new();
        let bound = HashSet::from([error.name.clone()]);
        for statement in &arm.body { opaque_reads(statement, &mut used, &bound); }
        if self.locals.iter().any(|local| used.contains(&local.name)) { return None; }
        let save = Statement::Expr(Expr::Binary {
            operator: "=".into(),
            left: Box::new(Expr::Variable(self.early.into())),
            right: Box::new(Expr::Call {
                callee: Box::new(Expr::Variable("Some".into())),
                arguments: vec![Expr::Variable(error.name.clone())],
            }),
        });
        let cleanup = std::mem::replace(&mut arm.body, vec![save, Statement::Break]);
        self.exit = Some((error, cleanup));
        Some(())
    }
}
fn outline_loop_error(
    body: &[Statement], outer: &[Parameter], types: &[ast::TypeDecl], early: &str,
) -> Option<(Vec<Statement>, Parameter, Vec<Statement>)> {
    let mut body = body.to_vec();
    let mut rewrite = LoopError { outer, types, early, locals: Vec::new(), exit: None };
    rewrite.rewrite(&mut body)?;
    let (error, cleanup) = rewrite.exit?;
    if ast::block_has_return(&body) || body.iter().any(statement_await) { return None; }
    Some((body, error, cleanup))
}
fn expr_has_return(expr: &Expr) -> bool {
    match expr {
        Expr::Case { scrutinee, arms } => {
            expr_has_return(scrutinee) || arms.iter().any(|arm| arm.body.iter().any(returns))
        }
        Expr::Try(t) => {
            t.body.iter().any(returns)
                || t.of_matcher.as_ref().is_some_and(|(_, e)| expr_has_return(e))
                || t.catch_matcher.as_ref().is_some_and(|(_, _, e)| expr_has_return(e))
                || t.after_body.iter().any(returns)
        }
        _ => children(expr).into_iter().any(expr_has_return),
    }
}
fn escapes(statement: &Statement, loops: usize) -> bool {
    match statement {
        Statement::Return(_) => true,
        Statement::Break | Statement::Continue => loops == 0,
        Statement::While { body, .. } | Statement::For { body, .. } => body.iter().any(|statement| escapes(statement, loops + 1)),
        _ => bodies(statement).into_iter().any(|statement| escapes(statement, loops)),
    }
}
pub(crate) fn needed(source: &ast::Function) -> bool {
    if propagation::needed(&source.body)
        || ast::block_has_expression(&source.body, &|e| matches!(e, Expr::Try(t) if try_needs_async_desugar(t)))
    {
        return true;
    }
    source.body.iter().enumerate().any(|(index, statement)| {
        (!bodies(statement).is_empty() && statement_await(statement)) ||
        expressions(statement).into_iter().any(inputs::needs_expression) ||
        (matches!(statement, Statement::If { .. } | Statement::While { .. } | Statement::For { .. } | Statement::Match{..}) &&
            expressions(statement).into_iter().any(has_await)) ||
        (returns(statement) && source.body[index + 1..].iter().any(statement_await))
    })
}
/// Expand source propagation before an Actor adapter changes its return ABI.
/// Callers must validate source types and ownership before this transformation.
pub fn expand_propagation(program:&ast::Program,function:&ast::Function)->Result<ast::Function>{
    let mut f = function.clone();
    desugar_async_try_in_function(program, &mut f)?;
    propagation::expand(program, &f)
}
pub fn has_propagation(body:&[Statement])->bool{propagation::needed(body)}
fn bare(expr: &Expr) -> &Expr { if let Expr::Group(value) = expr { bare(value) } else { expr } }
fn await_call(expr: &Expr) -> Result<Option<(String, Vec<Expr>)>> {
    let Expr::Unary { operator, operand } = bare(expr) else { return Ok(None); };
    if operator != "await" { return Ok(None); }
    let Expr::Call { callee, arguments } = bare(operand) else { return fail("await requires a named call"); };
    let Expr::Variable(callee) = bare(callee) else { return fail("await requires a named call"); };
    if arguments.iter().any(has_await) { return fail("await inside call arguments is not supported"); }
    Ok(Some((callee.clone(), arguments.clone())))
}
#[derive(Clone, Copy)]
struct Loop { exit: usize, header: usize }
struct Builder<'a> { keep_sync_tails: bool, nodes: Vec<Node>, functions: HashMap<&'a str, &'a ast::Function>, types:&'a [ast::TypeDecl], awaits: usize, result: Option<Type> }
impl Builder<'_> {
    fn node(&mut self, parameters: Vec<Parameter>) -> Result<usize> {
        if self.nodes.len() == MAX_SEGMENTS { return fail(format!("async control flow exceeds {MAX_SEGMENTS} segments")); }
        let index = self.nodes.len();
        self.nodes.push(Node { available: parameters.clone(), parameters, body: vec![], end: End::Complete });
        Ok(index)
    }
    fn sequence(&mut self, source: &[Statement], env: Vec<Parameter>, end: Option<usize>, loop_: Option<Loop>) -> Result<usize> {
        let entry = self.node(env.clone())?;
        self.sequence_into(entry, source, env, end, loop_)?;
        Ok(entry)
    }
    fn sequence_into(&mut self, mut entry: usize, mut source: &[Statement], mut env: Vec<Parameter>, end: Option<usize>, loop_: Option<Loop>) -> Result<()> {
        'seq: loop {
        let sync_tail = if self.keep_sync_tails && loop_.is_none() && matches!(source.last(), Some(Statement::Return(_))) {
            // An explicit final return gives the entire suffix the source ABI, including
            // early returns inside its loops. A surrounding loop could own break/continue.
            Some(source.iter().rposition(statement_await).map_or(0, |index| index + 1))
        } else { None };
        for (index, statement) in source.iter().enumerate() {
            if sync_tail == Some(index) {
                self.nodes[entry].body.extend_from_slice(&source[index..]);
                self.nodes[entry].available = env;
                return Ok(());
            }
            match statement {
                Statement::If { condition: Expr::Boolean(true), then_body, else_body }
                    if matches!(else_body.first(), Some(Statement::Let { name, .. }) if name.starts_with("__cel_async_acls_"))
                        && then_body.first().and_then(|st| match st {
                            Statement::Let { value, .. } | Statement::Expr(value) => await_call(value).ok().flatten(),
                            _ => None,
                        }).is_some() =>
                {
                    let Some(Statement::Let { name: cls_name, .. }) = else_body.first() else { unreachable!() };
                    let Some(Statement::Let { name: rsn_name, .. }) = else_body.get(1) else {
                        return fail("malformed async await fault handler");
                    };
                    let (trace_name, skip) = match else_body.get(2) {
                        Some(Statement::Let { name, .. }) if name.starts_with("__cel_async_atr_") => (Some(name.clone()), 3usize),
                        _ => (None, 2usize),
                    };
                    let join = self.node(env.clone())?;
                    let mut fault_env = env.clone();
                    fault_env.push(Parameter { name: cls_name.clone(), ty: hints::plain("atom") });
                    fault_env.push(Parameter { name: rsn_name.clone(), ty: hints::plain("atom") });
                    if let Some(ref tr) = trace_name {
                        fault_env.push(Parameter { name: tr.clone(), ty: hints::plain("String") });
                    }
                    let fault_target = self.sequence(&else_body[skip..], fault_env, Some(join), loop_)?;
                    let ((callee, arguments), binding) = match &then_body[0] {
                        Statement::Let { name, ty, value } => (
                            await_call(value)?.expect("verified await call"),
                            Some(Parameter {
                                name: name.clone(),
                                ty: ty.clone().ok_or_else(|| Error("async local type is missing".into()))?,
                            }),
                        ),
                        Statement::Expr(value) => (await_call(value)?.expect("verified await call"), None),
                        _ => unreachable!(),
                    };
                    self.awaits += 1;
                    let target = self.functions.get(callee.as_str()).copied()
                        .ok_or_else(|| Error(format!("await needs a declared signature for {callee}")))?;
                    if !target.is_async || !target.type_params.is_empty() || target.params.len() != arguments.len() {
                        return fail("await requires a concrete matching async signature");
                    }
                    let binding = binding.filter(|b| b.name != "_");
                    if binding.as_ref().is_some_and(|b| {
                        target.output.as_ref().map(celc_hir::Ty::from_ast) != Some(celc_hir::Ty::from_ast(&b.ty))
                    }) {
                        return fail(format!(
                            "await {callee} result annotation {:?} differs from callee result {:?}",
                            binding.as_ref().map(|b| &b.ty),
                            target.output
                        ));
                    }
                    let mut resume = env.clone();
                    if let Some(b) = &binding { resume.push(b.clone()); }
                    let next = self.sequence(&then_body[1..], resume, Some(join), loop_)?;
                    self.nodes[entry].available = env.clone();
                    self.nodes[entry].end = End::Await {
                        callee,
                        arguments: target.params.iter().cloned().zip(arguments).collect(),
                        result: target.output.clone(),
                        binding,
                        next,
                        fault: Some(AwaitFaultEnd {
                            target: fault_target,
                            cls_name: cls_name.clone(),
                            rsn_name: rsn_name.clone(),
                            trace_name,
                        }),
                    };
                    entry = join;
                    source = &source[index + 1..];
                    continue 'seq;
                }
                Statement::If { condition, then_body, else_body } if statement_await(statement) || escapes(statement, 0) => {
                    if has_await(condition) { return fail("await in a condition is not supported"); }
                    let join = self.node(env.clone())?;
                    let yes = self.sequence(then_body, env.clone(), Some(join), loop_)?;
                    let no = self.sequence(else_body, env.clone(), Some(join), loop_)?;
                    self.nodes[entry].available = env.clone();
                    self.nodes[entry].end = End::Branch { condition: condition.clone(), yes, no };
                    entry = join;
                    source = &source[index + 1..];
                    continue 'seq;
                }
                Statement::While { condition, body } if statement_await(statement) || escapes(statement, 0) => {
                    if has_await(condition) { return fail("await in a loop condition is not supported"); }
                    if self.keep_sync_tails && loop_.is_none() && !expr_has_return(condition) {
                        let early = format!("{PREFIX}early{}", self.nodes.len());
                        let exit = if statement_await(statement) {
                            outline_loop_error(body, &env, self.types, &early)
                        } else {
                            self.result.clone().filter(|ty| ty.name != celc_parser::VOID_TYPE).and_then(|ty| {
                                let body = rewrite_sync_loop_returns(body, &early)?;
                                let name = format!("{PREFIX}ret{}", self.nodes.len());
                                let ret = Statement::Return(Some(Expr::Variable(name.clone())));
                                Some((body, Parameter { name, ty }, vec![ret]))
                            })
                        };
                        if let Some((body, binding, exit)) = exit {
                            let opt_ty = Type { name: "Option".into(), arguments: vec![binding.ty.clone()] };
                            self.nodes[entry].body.push(Statement::Let {
                                name: early.clone(), ty: Some(opt_ty.clone()), value: Expr::Variable("None".into()),
                            });
                            self.nodes[entry].body.push(Statement::While { condition: condition.clone(), body });
                            let join = self.node(env.clone())?;
                            let binding_name = binding.name.clone();
                            let mut exit_env = env.clone();
                            exit_env.push(binding);
                            let exit = self.sequence(&exit, exit_env, None, None)?;
                            self.nodes[entry].available = env.clone();
                            self.nodes[entry].available.push(Parameter { name: early.clone(), ty: opt_ty });
                            self.nodes[entry].end = End::Match {
                                scrutinee: Expr::Variable(early),
                                arms: vec![
                                    (ast::Pattern::Variant { name: "Some".into(), binding: Some(binding_name) }, exit),
                                    (ast::Pattern::Variant { name: "None".into(), binding: None }, join),
                                ],
                            };
                            entry = join;
                            source = &source[index + 1..];
                            continue 'seq;
                        }
                    }
                    let exit = self.node(env.clone())?;
                    let header = self.node(env.clone())?;
                    let yes = self.sequence(body, env.clone(), Some(header), Some(Loop { exit, header }))?;
                    self.nodes[header].end = End::Branch { condition: condition.clone(), yes, no: exit };
                    self.nodes[entry].available = env.clone();
                    self.nodes[entry].end = End::Jump(header);
                    entry = exit;
                    source = &source[index + 1..];
                    continue 'seq;
                }
                Statement::Block(body) if statement_await(statement) || escapes(statement, 0) => {
                    let join = self.node(env.clone())?;
                    let target = self.sequence(body, env.clone(), Some(join), loop_)?;
                    self.nodes[entry].available = env.clone(); self.nodes[entry].end = End::Jump(target);
                    entry = join;
                    source = &source[index + 1..];
                    continue 'seq;
                }
                Statement::Break | Statement::Continue => {
                    let loop_ = loop_.ok_or_else(|| Error("async loop control outside a loop".into()))?;
                    self.nodes[entry].available = env;
                    self.nodes[entry].end = End::Jump(if matches!(statement, Statement::Break) { loop_.exit } else { loop_.header });
                    return Ok(());
                }
                Statement::Match {scrutinee,arms} if statement_await(statement) || escapes(statement, 0) => {
                    let Expr::Variable(name)=bare(scrutinee) else{return fail("async match input was not normalized");};
                    let ty=env.iter().find(|parameter|&parameter.name==name).ok_or_else(||Error("async match input type is missing".into()))?.ty.clone();
                    let join=self.node(env.clone())?;
                    let mut targets=vec![];
                    for arm in arms{
                        let mut inner=env.clone();
                        if let Some(parameter)=matching::binding(&ty,&arm.pattern,self.types)?{inner.push(parameter);}
                        targets.push((arm.pattern.clone(),self.sequence(&arm.body,inner,Some(join),loop_)?));
                    }
                    self.nodes[entry].available=env.clone();
                    self.nodes[entry].end=End::Match{scrutinee:scrutinee.clone(),arms:targets};
                    entry = join;
                    source = &source[index + 1..];
                    continue 'seq;
                }
                _ => {},
            }
            let (call, binding, returning) = match statement {
                Statement::Let { name, ty, value } => (await_call(value)?,
                    Some(Parameter { name: name.clone(), ty: ty.clone().ok_or_else(|| Error("async local type is missing".into()))? }), false),
                Statement::Expr(value) => (await_call(value)?, None, false),
                Statement::Return(Some(value)) => (await_call(value)?, self.result.clone().map(|ty|
                    Parameter { name: format!("{PREFIX}reply{}", self.awaits), ty }), true),
                _ => (None, None, false),
            };
            if let Some((callee, arguments)) = call {
                self.awaits += 1;
                let target = self.functions.get(callee.as_str()).copied().ok_or_else(|| Error(format!("await needs a declared signature for {callee}")))?;
                if !target.is_async || !target.type_params.is_empty() || target.params.len() != arguments.len() {
                    return fail("await requires a concrete matching async signature");
                }
                let binding = binding.filter(|binding| binding.name != "_");
                if binding.as_ref().is_some_and(|binding| target.output.as_ref().map(celc_hir::Ty::from_ast) != Some(celc_hir::Ty::from_ast(&binding.ty))) {
                    return fail(format!("await {callee} result annotation {:?} differs from callee result {:?}",binding.as_ref().map(|b|&b.ty),target.output));
                }
                let mut resume = env.clone();
                if let Some(binding) = &binding { resume.push(binding.clone()); }
                if returning {
                    let continuation = vec![Statement::Return(binding.as_ref().map(|binding| Expr::Variable(binding.name.clone())))];
                    let next = self.sequence(&continuation, resume, None, loop_)?;
                    self.nodes[entry].available = env;
                    self.nodes[entry].end = End::Await { callee, arguments: target.params.iter().cloned().zip(arguments).collect(),
                        result: target.output.clone(), binding, next, fault: None };
                    return Ok(());
                }
                let next = self.node(resume.clone())?;
                self.nodes[entry].available = env;
                self.nodes[entry].end = End::Await { callee, arguments: target.params.iter().cloned().zip(arguments).collect(),
                    result: target.output.clone(), binding, next, fault: None };
                entry = next;
                source = &source[index + 1..];
                env = resume;
                continue 'seq;
            }
            if expressions(statement).into_iter().any(has_await) { return fail("await must initialize a local or be an expression/return statement"); }
            self.nodes[entry].body.push(statement.clone());
            if let Statement::Let { name, ty: Some(ty), .. } = statement {
                if name != "_" { env.push(Parameter { name: name.clone(), ty: ty.clone() }); }
            }
            let is_div_call = matches!(
                statement,
                Statement::Expr(e) if matches!(
                    bare(e),
                    Expr::Call { callee, .. } if matches!(bare(callee), Expr::Variable(n) if ast::is_diverging_exception_intrinsic(n))
                )
            );
            if matches!(statement, Statement::Return(_)) || is_div_call {
                self.nodes[entry].available = env; return Ok(());
            }
        }
        self.nodes[entry].available = env;
        self.nodes[entry].end = if let Some(end) = end { End::Jump(end) } else {
            self.nodes[entry].body.push(Statement::Return(None)); End::Complete
        };
        return Ok(());
        }
    }
}
// Only a standalone assignment to a whole local kills its previous value. Field/index
// writes read the original root, and opaque synchronous control is conservative.
fn reads(expr: &Expr, used: &mut HashSet<String>, defined: &mut HashSet<String>) {
    match expr {
        Expr::Variable(name) => { if !defined.contains(name) { used.insert(name.clone()); } },
        Expr::Binary { operator, left, right } if matches!(operator.as_str(), "&&" | "||") => {
            reads(left, used, defined); reads(right, used, &mut defined.clone());
        }
        Expr::Case { scrutinee, arms } => {
            reads(scrutinee, used, defined);
            for arm in arms {
                let mut scope = defined.clone();
                if let ast::Pattern::Variant { binding: Some(name), .. } = &arm.pattern {
                    scope.insert(name.clone());
                }
                for statement in &arm.body {
                    opaque_reads(statement, used, &scope);
                    if let Statement::Let { name, .. } = statement { scope.insert(name.clone()); }
                }
            }
        }
        Expr::Try(t) => {
            let mut b_scope = defined.clone();
            for st in &t.body {
                opaque_reads(st, used, &b_scope);
                if let Statement::Let { name, .. } = st { b_scope.insert(name.clone()); }
            }
            if let Some((s, of_e)) = &t.of_matcher {
                let mut o_scope = defined.clone();
                o_scope.insert(s.clone());
                reads(of_e, used, &mut o_scope);
            }
            if let Some((s, _, catch_e)) = &t.catch_matcher {
                let mut c_scope = defined.clone();
                c_scope.insert(s.clone());
                reads(catch_e, used, &mut c_scope);
            }
            let mut a_scope = defined.clone();
            for st in &t.after_body {
                opaque_reads(st, used, &a_scope);
                if let Statement::Let { name, .. } = st { a_scope.insert(name.clone()); }
            }
        }
        Expr::Comprehension { .. } => for child in children(expr) { reads(child, used, &mut defined.clone()); },
        _ => for child in children(expr) { reads(child, used, defined); },
    }
}
fn opaque_reads(statement: &Statement, used: &mut HashSet<String>, defined: &HashSet<String>) {
    for expr in expressions(statement) { reads(expr, used, &mut defined.clone()); }
    for child in bodies(statement) { opaque_reads(child, used, defined); }
}
pub(crate) fn lower(program: &ast::Program, function: &str, retained: &[Parameter], keep_sync_tails: bool) -> Result<Vec<Segment>> {
    let mut normalized = program.clone();
    let source = normalized.items.iter_mut().find_map(|item| match item {
        Item::Function(source) if source.name == function => Some(source), _ => None,
    }).ok_or_else(|| Error("async control function is missing".into()))?;
    if source.name.starts_with(PREFIX) || source.params.iter().any(|parameter| parameter.name.starts_with(PREFIX)) || reserved(&source.body) {
        return fail("async control identifiers are reserved for the compiler");
    }
    if let Ok(pre_inferred) = celc_hir::infer_async_body(&normalized, function) {
        if let Some(slot) = normalized.items.iter_mut().find_map(|i| match i { Item::Function(f) if f.name == function => Some(f), _ => None }) {
            *slot = pre_inferred;
        }
    }
    if let Some(src_fn) = normalized.items.iter().find_map(|i| match i { Item::Function(f) if f.name == function => Some(f.clone()), _ => None }) {
        let mut desugared = src_fn;
        desugar_async_try_in_function(&normalized, &mut desugared)?;
        if let Some(slot) = normalized.items.iter_mut().find_map(|i| match i { Item::Function(f) if f.name == function => Some(f), _ => None }) {
            *slot = desugared;
        }
    }
    let inferred=celc_hir::infer_async_body(&normalized,function)
        .map_err(|errors| Error(errors.into_iter().map(|error|error.message).collect::<Vec<_>>().join("; ")))?;
    let expanded=propagation::expand(&normalized,&inferred)?;
    let body=inputs::expand(&normalized,&expanded,&mut 0)?;
    let source=normalized.items.iter_mut().find_map(|item|match item{Item::Function(f)if f.name==function=>Some(f),_=>None}).unwrap();
    *source=expanded;source.body=body;
    expand_for(&mut source.body, &mut 0)?;
    let mut source = celc_hir::infer_async_body(&normalized, function)
        .map_err(|errors| Error(errors.into_iter().map(|error| error.message).collect::<Vec<_>>().join("; ")))?;
    if source.output.is_some() {
        if let Some(Statement::Expr(value)) = source.body.last() {
            *source.body.last_mut().unwrap() = Statement::Return(Some(value.clone()));
        }
    }
    let functions = program.items.iter().filter_map(|item| match item {
        Item::Function(function) => Some((function.name.as_str(), function)), _ => None,
    }).collect();
    let mut builder = Builder { keep_sync_tails, nodes: vec![], functions, types:&program.types, awaits: 0, result: source.output.clone() };
    builder.sequence(&source.body, source.params.clone(), None, None)?;
    let mut reachable = HashSet::new(); let mut queue = vec![0];
    while let Some(index) = queue.pop() { if reachable.insert(index) { queue.extend(builder.nodes[index].end.targets()); } }
    let mut map = vec![usize::MAX; builder.nodes.len()];
    for (next, old) in (0..builder.nodes.len()).filter(|index| reachable.contains(index)).enumerate() { map[old] = next; }
    let mut nodes = builder.nodes.into_iter().enumerate().filter_map(|(index, mut node)| {
        if !reachable.contains(&index) { return None; } node.end.remap(&map); Some(node)
    }).collect::<Vec<_>>();
    let mut facts = Vec::new();
    for node in &nodes {
        let mut used = HashSet::new(); let mut defined = HashSet::new();
        for statement in &node.body {
            match statement {
                Statement::Let { name, value, .. } => { reads(value, &mut used, &mut defined); defined.insert(name.clone()); },
                Statement::Expr(value) => {
                    if let Some((name, right)) = assignment(value) { reads(right, &mut used, &mut defined); defined.insert(name.into()); }
                    else { reads(value, &mut used, &mut defined); }
                }
                Statement::Return(value) => if let Some(value) = value { reads(value, &mut used, &mut defined); },
                _ => opaque_reads(statement, &mut used, &defined),
            }
        }
        match &node.end {
            End::Complete => for value in retained { reads(&Expr::Variable(value.name.clone()), &mut used, &mut defined); },
            End::Await { arguments, .. } => for (_, value) in arguments { reads(value, &mut used, &mut defined); },
            End::Branch { condition, .. } => reads(condition, &mut used, &mut defined), End::Jump(_) => {},
            End::Match{scrutinee,..}=>reads(scrutinee,&mut used,&mut defined),
        }
        facts.push((used, defined));
    }
    let mut live = vec![HashSet::new(); nodes.len()];
    let mut iterations = 0usize;
    loop {
        let mut changed = false;
        for index in (0..nodes.len()).rev() {
            iterations += 1;
            if iterations > 1_048_576 { return fail("async liveness analysis exceeds its work budget"); }
            let mut out = HashSet::new();
            match &nodes[index].end {
                End::Await { binding, next, fault, .. } => {
                    let mut norm = live[*next].clone();
                    if let Some(b) = binding { norm.remove(&b.name); }
                    out.extend(norm);
                    if let Some(f) = fault {
                        let mut flt = live[f.target].clone();
                        flt.remove(&f.cls_name);
                        flt.remove(&f.rsn_name);
                        if let Some(ref tr) = f.trace_name { flt.remove(tr); }
                        out.extend(flt);
                    }
                }
                other => {
                    for next in other.targets() { out.extend(live[next].iter().cloned()); }
                }
            }
            out.retain(|name| !facts[index].1.contains(name));
            out.extend(facts[index].0.iter().cloned());
            // Local names in opaque scopes never become frame parameters.
            out.retain(|name| nodes[index].parameters.iter().any(|parameter| &parameter.name == name));
            if out != live[index] { live[index] = out; changed = true; }
        }
        if !changed { break; }
    }
    for (index, node) in nodes.iter_mut().enumerate().skip(1) { node.parameters.retain(|parameter| live[index].contains(&parameter.name)); }
    let mut output = Vec::new();
    for node in &nodes {
        let ensure = |parameters: &[Parameter]| -> Result<()> {
            if parameters.iter().any(|parameter| !node.available.iter().any(|actual| actual.name == parameter.name && actual.ty == parameter.ty)) {
                return fail("async edge refers to an unavailable or differently typed local");
            } Ok(())
        };
        let exit = match &node.end {
            End::Match{scrutinee,arms}=>{
                let targets=arms.iter().map(|(pattern,target)|{
                    let parameters=nodes[*target].parameters.clone();
                    let ordinary=parameters.iter().filter(|parameter|!matches!(pattern,ast::Pattern::Variant{binding:Some(name),..} if name==&parameter.name)).cloned().collect::<Vec<_>>();
                    ensure(&ordinary)?;
                    Ok(MatchTarget{pattern:pattern.clone(),target:*target,parameters})
                }).collect::<Result<_>>()?;
                Exit::Match{scrutinee:scrutinee.clone(),arms:targets}
            },
            End::Complete => { ensure(retained)?; Exit::Complete },
            End::Await { callee, arguments, result, binding, next, fault } => {
                let bind_result = binding.as_ref().is_some_and(|b| nodes[*next].parameters.iter().any(|p| p.name == b.name));
                if let Some(f) = fault {
                    let is_exc_param = |p: &Parameter| {
                        p.name == f.cls_name
                            || p.name == f.rsn_name
                            || f.trace_name.as_deref() == Some(p.name.as_str())
                    };
                    let norm_ordinary: Vec<Parameter> = nodes[*next]
                        .parameters
                        .iter()
                        .filter(|p| binding.as_ref().is_none_or(|b| b.name != p.name))
                        .cloned()
                        .collect();
                    let fault_ordinary: Vec<Parameter> = nodes[f.target]
                        .parameters
                        .iter()
                        .filter(|p| !is_exc_param(p))
                        .cloned()
                        .collect();
                    ensure(&norm_ordinary)?;
                    ensure(&fault_ordinary)?;
                    let carry: Vec<Parameter> = node
                        .available
                        .iter()
                        .filter(|p| norm_ordinary.iter().chain(&fault_ordinary).any(|t| t.name == p.name))
                        .cloned()
                        .collect();
                    let norm_slots: Vec<usize> = norm_ordinary
                        .iter()
                        .map(|p| {
                            carry
                                .iter()
                                .position(|c| c.name == p.name)
                                .ok_or_else(|| Error("async await normal local is missing".into()))
                        })
                        .collect::<Result<_>>()?;
                    let fault_slots: Vec<usize> = fault_ordinary
                        .iter()
                        .map(|p| {
                            carry
                                .iter()
                                .position(|c| c.name == p.name)
                                .ok_or_else(|| Error("async await fault local is missing".into()))
                        })
                        .collect::<Result<_>>()?;
                    let identity_norm = norm_slots.len() == carry.len()
                        && norm_slots.iter().enumerate().all(|(i, &s)| i == s);
                    Exit::Await {
                        callee: callee.clone(),
                        arguments: arguments.clone(),
                        result: result.clone(),
                        carry,
                        bind_result,
                        next: *next,
                        normal_slots: (!identity_norm).then_some(norm_slots),
                        fault: Some(AwaitFault {
                            target: f.target,
                            slots: fault_slots,
                            has_trace: f.trace_name.is_some(),
                        }),
                    }
                } else {
                    let carry = nodes[*next]
                        .parameters
                        .iter()
                        .filter(|p| binding.as_ref().is_none_or(|b| b.name != p.name))
                        .cloned()
                        .collect::<Vec<_>>();
                    ensure(&carry)?;
                    Exit::Await {
                        callee: callee.clone(),
                        arguments: arguments.clone(),
                        result: result.clone(),
                        carry,
                        bind_result,
                        next: *next,
                        normal_slots: None,
                        fault: None,
                    }
                }
            }
            End::Jump(next) => { let carry = nodes[*next].parameters.clone(); ensure(&carry)?; Exit::Jump { next: *next, carry } },
            End::Branch { condition, yes, no } => {
                let carry = node.available.iter().filter(|parameter| nodes[*yes].parameters.iter().chain(&nodes[*no].parameters)
                    .any(|target| target.name == parameter.name)).cloned().collect::<Vec<_>>();
                let edge = |target: usize| -> Result<Edge> {
                    ensure(&nodes[target].parameters)?;
                    let slots = nodes[target].parameters.iter().map(|parameter| carry.iter().position(|value| value.name == parameter.name)
                        .ok_or_else(|| Error("async branch local is missing".into()))).collect::<Result<_>>()?;
                    Ok(Edge { target, slots })
                };
                Exit::Branch { condition: condition.clone(), yes: edge(*yes)?, no: edge(*no)?, carry }
            }
        };
        // A whole-local reinitialization need not carry the dead old value.
        // Reintroduce that lexical slot as a typed let in its new MIR segment.
        let mut declared = node.parameters.iter().map(|parameter| parameter.name.clone()).collect::<HashSet<_>>();
        let mut body = node.body.clone();
        for statement in &mut body {
            if let Statement::Expr(value) = statement {
                if let Some((name, right)) = assignment(value) {
                    if !declared.contains(name) {
                        let parameter = node.available.iter().find(|parameter| parameter.name == name)
                            .ok_or_else(|| Error("async assignment target type is missing".into()))?;
                        *statement = Statement::Let { name: name.into(), ty: Some(parameter.ty.clone()), value: right.clone() };
                    }
                }
            }
            if let Statement::Let { name, .. } = statement { declared.insert(name.clone()); }
        }
        output.push(Segment { parameters: node.parameters.clone(), body, exit });
    }
    Ok(output)
}
fn reserved(body: &[Statement]) -> bool {
    body.iter().any(|statement| {
        let local = match statement {
            Statement::Let { name, .. } | Statement::For { name, .. } => name.starts_with(PREFIX),
            Statement::Match { arms, .. } => arms.iter().any(|arm| matches!(&arm.pattern,
                ast::Pattern::Variant { binding: Some(name), .. } if name.starts_with(PREFIX))),
            _ => false,
        };
        local || bodies(statement).iter().any(|statement| reserved(std::slice::from_ref(*statement)))
    })
}
// A collection for loop owns one snapshot, reads each element as an independent
// value and advances its private cursor before user code (including continue).
// All generated names remain inside a lexical block and never become Shell bindings.
fn expand_for_expr(expr: &mut Expr, ordinal: &mut usize) -> Result<()> {
    match expr {
        Expr::Case { scrutinee, arms } => {
            expand_for_expr(scrutinee, ordinal)?;
            for arm in arms { expand_for(&mut arm.body, ordinal)?; }
        }
        Expr::Try(t) => {
            expand_for(&mut t.body, ordinal)?;
            if let Some((_, of_e)) = &mut t.of_matcher { expand_for_expr(of_e, ordinal)?; }
            if let Some((_, _, catch_e)) = &mut t.catch_matcher { expand_for_expr(catch_e, ordinal)?; }
            expand_for(&mut t.after_body, ordinal)?;
        }
        Expr::Unary { operand, .. } | Expr::Group(operand) | Expr::Field { base: operand, .. }
        | Expr::Typed { expression: operand, .. } => expand_for_expr(operand, ordinal)?,
        Expr::Binary { left, right, .. } | Expr::Index { base: left, index: right } => {
            expand_for_expr(left, ordinal)?; expand_for_expr(right, ordinal)?;
        }
        Expr::Call { callee, arguments } => {
            expand_for_expr(callee, ordinal)?;
            for arg in arguments { expand_for_expr(arg, ordinal)?; }
        }
        Expr::Record { fields, .. } => for (_, v) in fields { expand_for_expr(v, ordinal)?; },
        Expr::Array(values) => for v in values { expand_for_expr(v, ordinal)?; },
        Expr::Slice { base, start, end } => {
            expand_for_expr(base, ordinal)?;
            if let Some(s) = start { expand_for_expr(s, ordinal)?; }
            if let Some(e) = end { expand_for_expr(e, ordinal)?; }
        }
        Expr::MapLiteral(entries) => for (k, v) in entries { expand_for_expr(k, ordinal)?; expand_for_expr(v, ordinal)?; },
        Expr::BinaryLiteral(values) => for v in values { expand_for_expr(v, ordinal)?; },
        Expr::Comprehension { output, qualifiers } => {
            match output {
                ast::ComprehensionOutput::List(value) => expand_for_expr(value, ordinal)?,
                ast::ComprehensionOutput::Map { key, value } => {
                    expand_for_expr(key, ordinal)?;
                    expand_for_expr(value, ordinal)?;
                }
                ast::ComprehensionOutput::Binary(values) => for v in values { expand_for_expr(v, ordinal)?; },
            }
            for qualifier in qualifiers {
                match qualifier {
                    ast::Qualifier::Generate { iterable, .. }
                    | ast::Qualifier::MapGenerate { iterable, .. }
                    | ast::Qualifier::BinaryGenerate { iterable, .. } => expand_for_expr(iterable, ordinal)?,
                    ast::Qualifier::Filter(condition) => expand_for_expr(condition, ordinal)?,
                }
            }
        }
        _ => {}
    }
    Ok(())
}
fn expand_for(body: &mut Vec<Statement>, ordinal: &mut usize) -> Result<()> {
    for statement in body {
        match statement {
            Statement::Let { value, .. } | Statement::Expr(value) | Statement::Return(Some(value)) => expand_for_expr(value, ordinal)?,
            Statement::Block(body) => expand_for(body, ordinal)?,
            Statement::While { condition, body } => { expand_for_expr(condition, ordinal)?; expand_for(body, ordinal)?; },
            Statement::If { condition, then_body, else_body } => {
                expand_for_expr(condition, ordinal)?;
                expand_for(then_body, ordinal)?;
                expand_for(else_body, ordinal)?;
            }
            Statement::Match { scrutinee, arms } => {
                expand_for_expr(scrutinee, ordinal)?;
                for arm in arms { expand_for(&mut arm.body, ordinal)?; }
            }
            Statement::For { name, iterable, body } => {
                if has_await(iterable) { return fail("await in a for iterable is not supported"); }
                expand_for_expr(iterable, ordinal)?;
                let snapshot = format!("{PREFIX}collection{ordinal}");
                let cursor = format!("{PREFIX}cursor{ordinal}"); *ordinal += 1;
                expand_for(body, ordinal)?;
                let variable = |name: &str| Expr::Variable(name.into());
                let call = |name: &str, arguments| Expr::Call { callee: Box::new(variable(name)), arguments };
                let mut inner = vec![];
                if name != "_" { inner.push(Statement::Let { name: name.clone(), ty: None,
                    value: call("clone", vec![Expr::Index { base: Box::new(variable(&snapshot)), index: Box::new(variable(&cursor)) }]) }); }
                inner.push(Statement::Expr(Expr::Binary { operator: "+=".into(), left: Box::new(variable(&cursor)), right: Box::new(Expr::Integer(1)) }));
                inner.extend(body.iter().cloned());
                *statement = Statement::Block(vec![
                    Statement::Let { name: snapshot.clone(), ty: None, value: call("clone", vec![iterable.clone()]) },
                    Statement::Let { name: cursor.clone(), ty: Some(Type { name: "u64".into(), arguments: vec![] }), value: Expr::Integer(0) },
                    Statement::While { condition: Expr::Binary { operator: "<".into(), left: Box::new(variable(&cursor)),
                        right: Box::new(call("len", vec![variable(&snapshot)])) }, body: inner },
                ]);
            }
            _ => {},
        }
    } Ok(())
}
fn assignment(expr: &Expr) -> Option<(&str, &Expr)> {
    if let Expr::Binary { operator, left, right } = bare(expr) {
        if operator == "=" { if let Expr::Variable(name) = bare(left) { return Some((name, right)); } }
    } None
}

/// Validate a branch projection before indexing values or constructing a frame.
pub fn verify_edge(edge: &Edge, carry: &[celc_mir::sum_layout::ValueShape], parameters: &[celc_mir::sum_layout::ValueShape]) -> Result<()> {
    if edge.slots.len() != parameters.len() || edge.slots.windows(2).any(|pair| pair[0] >= pair[1]) ||
        edge.slots.iter().zip(parameters).any(|(index, shape)| carry.get(*index) != Some(shape)) {
        return fail("async branch projection differs from target parameters");
    } Ok(())
}

fn try_needs_async_desugar(t: &ast::TryCatchExpr) -> bool {
    let e = Expr::Try(Box::new(t.clone()));
    has_await(&e)
        || expr_has_return(&e)
        || propagation::has_try(&e)
        || t.body.iter().any(|s| escapes(s, 0))
}

#[derive(Clone)]
struct FaultSink {
    flag: String,
    cls: String,
    rsn: String,
    trace: Option<String>,
}

fn is_infallible_sync_expr(expr: &Expr) -> bool {
    match bare(expr) {
        Expr::Integer(_)
        | Expr::UnsignedInteger(_)
        | Expr::WideInteger(_)
        | Expr::Float(_)
        | Expr::Boolean(_)
        | Expr::String(_)
        | Expr::Atom(_)
        | Expr::Char(_)
        | Expr::Variable(_) => true,
        Expr::Field { base, .. } => is_infallible_sync_expr(base),
        Expr::Record { fields, .. } => fields.iter().all(|(_, v)| is_infallible_sync_expr(v)),
        Expr::Array(vs) => vs.iter().all(is_infallible_sync_expr),
        Expr::Call { callee, arguments } => {
            matches!(
                bare(callee),
                Expr::Variable(n) if matches!(n.as_str(), "vec_new" | "map_new" | "binary_new" | "Some" | "None" | "Ok" | "Err" | "clone")
            ) && arguments.iter().all(is_infallible_sync_expr)
        }
        _ => false,
    }
}

fn stmt_has_loop_ctl(st: &Statement) -> bool {
    match st {
        Statement::Break | Statement::Continue => true,
        Statement::While { .. } | Statement::For { .. } => false,
        _ => bodies(st).into_iter().any(stmt_has_loop_ctl),
    }
}

fn is_sync_non_escaping(st: &Statement) -> bool {
    !statement_await(st) && !returns(st) && !stmt_has_loop_ctl(st)
}

fn expr_only_reads_compiler_or_literals(expr: &Expr) -> bool {
    match bare(expr) {
        Expr::Integer(_)
        | Expr::UnsignedInteger(_)
        | Expr::WideInteger(_)
        | Expr::Float(_)
        | Expr::Boolean(_)
        | Expr::String(_)
        | Expr::Atom(_)
        | Expr::Char(_) => true,
        Expr::Variable(n) => n.starts_with("__cel_async_"),
        Expr::Call { callee, arguments } => {
            matches!(bare(callee), Expr::Variable(n) if matches!(n.as_str(), "Ok" | "Err" | "Some" | "None"))
                && arguments.iter().all(expr_only_reads_compiler_or_literals)
        }
        _ => false,
    }
}

fn block_has_sync_loop_with_return(stmts: &[Statement]) -> bool {
    stmts.iter().any(|st| match st {
        Statement::While { body, .. } | Statement::For { body, .. } => {
            !body.iter().any(statement_await) && (returns(st) || propagation::needed(body))
        }
        _ => bodies(st).iter().any(|child| block_has_sync_loop_with_return(std::slice::from_ref(*child))),
    })
}

fn block_always_returns_or_diverges(stmts: &[Statement]) -> bool {
    let Some(last) = stmts.last() else { return false };
    match last {
        Statement::Return(_) | Statement::Break | Statement::Continue => true,
        Statement::Block(b) => block_always_returns_or_diverges(b),
        Statement::If { then_body, else_body, .. } => {
            !else_body.is_empty()
                && block_always_returns_or_diverges(then_body)
                && block_always_returns_or_diverges(else_body)
        }
        Statement::Match { arms, .. } => {
            !arms.is_empty() && arms.iter().all(|a| block_always_returns_or_diverges(&a.body))
        }
        Statement::Expr(e) => match bare(e) {
            Expr::Call { callee, .. }
                if matches!(bare(callee), Expr::Variable(n) if ast::is_diverging_exception_intrinsic(n)) =>
            {
                true
            }
            Expr::Try(inner) if inner.catch_matcher.is_none() && inner.of_matcher.is_none() => {
                block_always_returns_or_diverges(&inner.body)
            }
            _ => false,
        },
        _ => false,
    }
}

fn rewrite_rethrow_in_expr(expr: &mut Expr, cls_var: &str, rsn_var: &str) {
    match expr {
        Expr::Call { callee, arguments } => {
            if matches!(bare(callee), Expr::Variable(n) if n == ast::RETHROW_INTRINSIC) && arguments.is_empty() {
                **callee = Expr::Variable("raise".into());
                *arguments = vec![Expr::Variable(cls_var.into()), Expr::Variable(rsn_var.into())];
                return;
            }
            rewrite_rethrow_in_expr(callee, cls_var, rsn_var);
            for a in arguments {
                rewrite_rethrow_in_expr(a, cls_var, rsn_var);
            }
        }
        Expr::Case { scrutinee, arms } => {
            rewrite_rethrow_in_expr(scrutinee, cls_var, rsn_var);
            for arm in arms {
                rewrite_rethrow_in_stmts(&mut arm.body, cls_var, rsn_var);
            }
        }
        Expr::Try(t) => {
            rewrite_rethrow_in_stmts(&mut t.body, cls_var, rsn_var);
            if let Some((_, of_e)) = &mut t.of_matcher {
                rewrite_rethrow_in_expr(of_e, cls_var, rsn_var);
            }
            // Do not rewrite inside a nested `catch` that owns its own active exception!
            if t.catch_matcher.is_none() {
                // no catch_matcher
            }
            rewrite_rethrow_in_stmts(&mut t.after_body, cls_var, rsn_var);
        }
        Expr::Group(inner)
        | Expr::Unary { operand: inner, .. }
        | Expr::Field { base: inner, .. }
        | Expr::Typed { expression: inner, .. } => rewrite_rethrow_in_expr(inner, cls_var, rsn_var),
        Expr::Binary { left, right, .. } | Expr::Index { base: left, index: right } => {
            rewrite_rethrow_in_expr(left, cls_var, rsn_var);
            rewrite_rethrow_in_expr(right, cls_var, rsn_var);
        }
        Expr::Slice { base, start, end } => {
            rewrite_rethrow_in_expr(base, cls_var, rsn_var);
            if let Some(s) = start { rewrite_rethrow_in_expr(s, cls_var, rsn_var); }
            if let Some(e) = end { rewrite_rethrow_in_expr(e, cls_var, rsn_var); }
        }
        Expr::Record { fields, .. } => {
            for (_, v) in fields { rewrite_rethrow_in_expr(v, cls_var, rsn_var); }
        }
        Expr::Array(vs) | Expr::BinaryLiteral(vs) => {
            for v in vs { rewrite_rethrow_in_expr(v, cls_var, rsn_var); }
        }
        Expr::MapLiteral(kvs) => {
            for (k, v) in kvs {
                rewrite_rethrow_in_expr(k, cls_var, rsn_var);
                rewrite_rethrow_in_expr(v, cls_var, rsn_var);
            }
        }
        _ => {}
    }
}

fn rewrite_rethrow_in_stmts(stmts: &mut [Statement], cls_var: &str, rsn_var: &str) {
    for st in stmts {
        match st {
            Statement::Let { value, .. } | Statement::Expr(value) | Statement::Return(Some(value)) => {
                rewrite_rethrow_in_expr(value, cls_var, rsn_var);
            }
            Statement::Block(b) => rewrite_rethrow_in_stmts(b, cls_var, rsn_var),
            Statement::If { condition, then_body, else_body } => {
                rewrite_rethrow_in_expr(condition, cls_var, rsn_var);
                rewrite_rethrow_in_stmts(then_body, cls_var, rsn_var);
                rewrite_rethrow_in_stmts(else_body, cls_var, rsn_var);
            }
            Statement::While { condition, body } => {
                rewrite_rethrow_in_expr(condition, cls_var, rsn_var);
                rewrite_rethrow_in_stmts(body, cls_var, rsn_var);
            }
            Statement::For { iterable, body, .. } => {
                rewrite_rethrow_in_expr(iterable, cls_var, rsn_var);
                rewrite_rethrow_in_stmts(body, cls_var, rsn_var);
            }
            Statement::Match { scrutinee, arms } => {
                rewrite_rethrow_in_expr(scrutinee, cls_var, rsn_var);
                for arm in arms {
                    rewrite_rethrow_in_stmts(&mut arm.body, cls_var, rsn_var);
                }
            }
            Statement::Return(None) | Statement::Break | Statement::Continue => {}
        }
    }
}

struct AsyncTryDesugar<'a> {
    hints: hints::Hints<'a>,
    try_depth: usize,
    ordinal: usize,
}

impl<'a> AsyncTryDesugar<'a> {
    fn fresh(&mut self, tag: &str) -> String {
        let n = self.ordinal;
        self.ordinal += 1;
        format!("__cel_async_{tag}_{n}")
    }

    fn inject_after_in_expr(&mut self, expr: &mut Expr, after_clean: &[Statement], rel_loop_depth: usize) {
        match expr {
            Expr::Case { scrutinee, arms } => {
                self.inject_after_in_expr(scrutinee, after_clean, rel_loop_depth);
                for arm in arms {
                    arm.body = self.inject_after_before_exits(&arm.body, after_clean, rel_loop_depth);
                }
            }
            Expr::Try(t) => {
                t.body = self.inject_after_before_exits(&t.body, after_clean, rel_loop_depth);
                if let Some((_, e)) = &mut t.of_matcher {
                    self.inject_after_in_expr(e, after_clean, rel_loop_depth);
                }
                if let Some((_, _, e)) = &mut t.catch_matcher {
                    self.inject_after_in_expr(e, after_clean, rel_loop_depth);
                }
                t.after_body = self.inject_after_before_exits(&t.after_body, after_clean, rel_loop_depth);
            }
            _ => {
                ast::ast_walk::children(expr, &mut |child| {
                    self.inject_after_in_expr(child, after_clean, rel_loop_depth);
                });
            }
        }
    }

    fn inject_after_before_exits(
        &mut self,
        stmts: &[Statement],
        after_clean: &[Statement],
        rel_loop_depth: usize,
    ) -> Vec<Statement> {
        let mut out = Vec::with_capacity(stmts.len());
        for st in stmts {
            match st {
                Statement::Return(Some(val)) => {
                    let mut v = val.clone();
                    self.inject_after_in_expr(&mut v, after_clean, rel_loop_depth);
                    let already_saved = expr_only_reads_compiler_or_literals(&v);
                    if already_saved {
                        out.extend_from_slice(after_clean);
                        out.push(Statement::Return(Some(v)));
                    } else {
                        let ret_tmp = self.fresh("ret");
                        out.push(Statement::Let {
                            name: ret_tmp.clone(),
                            ty: self.hints.result.clone(),
                            value: v,
                        });
                        out.extend_from_slice(after_clean);
                        out.push(Statement::Return(Some(Expr::Variable(ret_tmp))));
                    }
                }
                Statement::Return(None) => {
                    out.extend_from_slice(after_clean);
                    out.push(Statement::Return(None));
                }
                Statement::Break if rel_loop_depth == 0 => {
                    out.extend_from_slice(after_clean);
                    out.push(Statement::Break);
                }
                Statement::Continue if rel_loop_depth == 0 => {
                    out.extend_from_slice(after_clean);
                    out.push(Statement::Continue);
                }
                Statement::Let { name, ty, value } => {
                    let mut v = value.clone();
                    self.inject_after_in_expr(&mut v, after_clean, rel_loop_depth);
                    out.push(Statement::Let { name: name.clone(), ty: ty.clone(), value: v });
                }
                Statement::Expr(e) => {
                    let mut v = e.clone();
                    self.inject_after_in_expr(&mut v, after_clean, rel_loop_depth);
                    out.push(Statement::Expr(v));
                }
                Statement::Block(b) => {
                    out.push(Statement::Block(self.inject_after_before_exits(b, after_clean, rel_loop_depth)));
                }
                Statement::If { condition, then_body, else_body } => {
                    let mut c = condition.clone();
                    self.inject_after_in_expr(&mut c, after_clean, rel_loop_depth);
                    out.push(Statement::If {
                        condition: c,
                        then_body: self.inject_after_before_exits(then_body, after_clean, rel_loop_depth),
                        else_body: self.inject_after_before_exits(else_body, after_clean, rel_loop_depth),
                    });
                }
                Statement::While { condition, body } => {
                    let mut c = condition.clone();
                    self.inject_after_in_expr(&mut c, after_clean, rel_loop_depth);
                    out.push(Statement::While {
                        condition: c,
                        body: self.inject_after_before_exits(body, after_clean, rel_loop_depth + 1),
                    });
                }
                Statement::For { name, iterable, body } => {
                    let mut it = iterable.clone();
                    self.inject_after_in_expr(&mut it, after_clean, rel_loop_depth);
                    out.push(Statement::For {
                        name: name.clone(),
                        iterable: it,
                        body: self.inject_after_before_exits(body, after_clean, rel_loop_depth + 1),
                    });
                }
                Statement::Match { scrutinee, arms } => {
                    let mut s = scrutinee.clone();
                    self.inject_after_in_expr(&mut s, after_clean, rel_loop_depth);
                    let new_arms = arms
                        .iter()
                        .map(|a| ast::MatchArm {
                            pattern: a.pattern.clone(),
                            body: self.inject_after_before_exits(&a.body, after_clean, rel_loop_depth),
                        })
                        .collect();
                    out.push(Statement::Match { scrutinee: s, arms: new_arms });
                }
                other => out.push(other.clone()),
            }
        }
        out
    }

    fn build_catch_record_stmts(&mut self, sink: &FaultSink, c_var: &str, tail_expr: Option<Expr>) -> (bool, Box<Expr>) {
        let has_trace = sink.trace.is_some();
        let arity = if has_trace { 3 } else { 2 };
        let assign = |lhs: &str, rhs: Expr| {
            Statement::Expr(Expr::Binary {
                operator: "=".into(),
                left: Box::new(Expr::Variable(lhs.into())),
                right: Box::new(rhs),
            })
        };
        let mut body = vec![
            assign(&sink.flag, Expr::Boolean(true)),
            assign(
                &sink.cls,
                Expr::Field {
                    base: Box::new(Expr::Variable(c_var.into())),
                    name: ast::tuple_field(arity, 0),
                },
            ),
            assign(
                &sink.rsn,
                Expr::Field {
                    base: Box::new(Expr::Variable(c_var.into())),
                    name: ast::tuple_field(arity, 1),
                },
            ),
        ];
        if let Some(tr_var) = &sink.trace {
            body.push(assign(
                tr_var,
                Expr::Field {
                    base: Box::new(Expr::Variable(c_var.into())),
                    name: ast::tuple_field(3, 2),
                },
            ));
        }
        if let Some(tail) = tail_expr {
            body.push(Statement::Expr(tail));
        }
        let catch_case = Expr::Case {
            scrutinee: Box::new(Expr::Boolean(true)),
            arms: vec![ast::MatchArm {
                pattern: ast::Pattern::Wildcard,
                body,
            }],
        };
        (has_trace, Box::new(catch_case))
    }

    fn build_await_fault_else(&mut self, sink: &FaultSink) -> Vec<Statement> {
        let cls_v = self.fresh("acls");
        let rsn_v = self.fresh("arsn");
        let tr_v = sink.trace.as_ref().map(|_| self.fresh("atr"));
        let assign = |lhs: &str, rhs: Expr| {
            Statement::Expr(Expr::Binary {
                operator: "=".into(),
                left: Box::new(Expr::Variable(lhs.into())),
                right: Box::new(rhs),
            })
        };
        let mut body = vec![
            Statement::Let {
                name: cls_v.clone(),
                ty: Some(hints::plain("atom")),
                value: Expr::Atom("error".into()),
            },
            Statement::Let {
                name: rsn_v.clone(),
                ty: Some(hints::plain("atom")),
                value: Expr::Atom("undef".into()),
            },
        ];
        if let Some(ref tv) = tr_v {
            body.push(Statement::Let {
                name: tv.clone(),
                ty: Some(hints::plain("String")),
                value: Expr::String(String::new()),
            });
        }
        body.push(assign(&sink.flag, Expr::Boolean(true)));
        body.push(assign(&sink.cls, Expr::Variable(cls_v)));
        body.push(assign(&sink.rsn, Expr::Variable(rsn_v)));
        if let (Some(dst_tr), Some(tv)) = (&sink.trace, tr_v) {
            body.push(assign(dst_tr, Expr::Variable(tv)));
        }
        body
    }

    fn wrap_void_sync_chunk(&mut self, chunk: Vec<Statement>, sink: &FaultSink) -> Statement {
        let c_var = self.fresh("sc");
        let (ht, catch_case) = self.build_catch_record_stmts(sink, &c_var, None);
        Statement::Expr(Expr::Try(Box::new(ast::TryCatchExpr {
            body: chunk,
            of_matcher: None,
            catch_matcher: Some((c_var, ht, catch_case)),
            after_body: Vec::new(),
        })))
    }

    fn guard_sync_stmts(&mut self, stmts: &[Statement], sink: &FaultSink) -> Result<Vec<Statement>> {
        if stmts.is_empty() {
            return Ok(Vec::new());
        }
        let not_faulted = || Expr::Unary {
            operator: "!".into(),
            operand: Box::new(Expr::Variable(sink.flag.clone())),
        };

        // Pass through leading infallible sync `Let`s directly without nesting!
        if let Statement::Let { name, ty, value } = &stmts[0] {
            if is_sync_non_escaping(&stmts[0]) && is_infallible_sync_expr(value) {
                let inferred = ty.clone().or_else(|| self.hints.ty(value, None));
                if let Some(t) = &inferred {
                    self.hints.locals.insert(name.clone(), t.clone());
                }
                let mut out = vec![stmts[0].clone()];
                out.extend(self.guard_sync_stmts(&stmts[1..], sink)?);
                return Ok(out);
            }
        }

        // Accumulate consecutive non-binding sync non-escaping statements.
        let mut prefix_chunk: Vec<Statement> = Vec::new();
        let mut idx = 0usize;
        while idx < stmts.len() && is_sync_non_escaping(&stmts[idx]) {
            match &stmts[idx] {
                Statement::Let { name, .. } if name != "_" => break,
                _ => {
                    prefix_chunk.push(stmts[idx].clone());
                    idx += 1;
                }
            }
        }

        // Case A: Next statement is a fallible synchronous `Let { name, ty, value }`.
        // Fold `prefix_chunk` + `Some(value)` into ONE `Option<T>` synchronous `Try`!
        if idx < stmts.len() && is_sync_non_escaping(&stmts[idx]) {
            if let Statement::Let { name, ty, value } = &stmts[idx] {
                let var_ty = ty
                    .clone()
                    .or_else(|| self.hints.ty(value, None))
                    .ok_or_else(|| Error(format!("cannot infer async try local `{name}` type")))?;
                let opt_ty = Type {
                    name: "Option".into(),
                    arguments: vec![var_ty.clone()],
                };
                let opt_var = self.fresh("sopt");
                let c_var = self.fresh("sc");
                let none_expr = Expr::Call {
                    callee: Box::new(Expr::Variable("None".into())),
                    arguments: Vec::new(),
                };
                let (ht, catch_case) = self.build_catch_record_stmts(sink, &c_var, Some(none_expr));
                let mut try_body = prefix_chunk;
                try_body.push(Statement::Expr(Expr::Call {
                    callee: Box::new(Expr::Variable("Some".into())),
                    arguments: vec![value.clone()],
                }));
                let let_opt = Statement::Let {
                    name: opt_var.clone(),
                    ty: Some(opt_ty.clone()),
                    value: Expr::Try(Box::new(ast::TryCatchExpr {
                        body: try_body,
                        of_matcher: None,
                        catch_matcher: Some((c_var, ht, catch_case)),
                        after_body: Vec::new(),
                    })),
                };
                self.hints.locals.insert(opt_var.clone(), opt_ty);
                self.hints.locals.insert(name.clone(), var_ty);
                let rest_guarded = self.guard_sync_stmts(&stmts[idx + 1..], sink)?;
                let match_stmt = Statement::Match {
                    scrutinee: Expr::Variable(opt_var),
                    arms: vec![
                        ast::MatchArm {
                            pattern: ast::Pattern::Variant {
                                name: "Some".into(),
                                binding: Some(name.clone()),
                            },
                            body: rest_guarded,
                        },
                        ast::MatchArm {
                            pattern: ast::Pattern::Variant {
                                name: "None".into(),
                                binding: None,
                            },
                            body: Vec::new(),
                        },
                    ],
                };
                return Ok(vec![let_opt, match_stmt]);
            }
        }

        // Case B: We have a non-empty `prefix_chunk` followed by end-of-block or an async/escaping statement.
        if !prefix_chunk.is_empty() {
            let try_stmt = self.wrap_void_sync_chunk(prefix_chunk, sink);
            let rest = &stmts[idx..];
            if rest.is_empty() {
                return Ok(vec![try_stmt]);
            }
            let rest_guarded = self.guard_sync_stmts(rest, sink)?;
            return Ok(vec![
                try_stmt,
                Statement::If {
                    condition: not_faulted(),
                    then_body: rest_guarded,
                    else_body: Vec::new(),
                },
            ]);
        }

        // Case C: `stmts[0]` is an async or control-escaping statement.
        let rest = &stmts[1..];
        let mut head_out: Vec<Statement> = Vec::new();
        let mut can_continue_faulted = true;
        match &stmts[0] {
            Statement::Let { name, ty, value } => {
                if let Some((callee, args)) = await_call(value)? {
                    if args.iter().any(|a| !is_infallible_sync_expr(a)) {
                        let arg_hints = self.hints.arguments(&callee, ty.as_ref(), &args);
                        let mut expanded = Vec::new();
                        let mut tmp_args = Vec::with_capacity(args.len());
                        for (idx, a) in args.into_iter().enumerate() {
                            if is_infallible_sync_expr(&a) {
                                tmp_args.push(a);
                            } else {
                                let expected = arg_hints.get(idx).and_then(Option::as_ref);
                                let aty = self.hints.ty(&a, expected);
                                let tname = self.fresh("aarg");
                                if let Some(ref t) = aty {
                                    self.hints.locals.insert(tname.clone(), t.clone());
                                }
                                expanded.push(Statement::Let { name: tname.clone(), ty: aty, value: a });
                                tmp_args.push(Expr::Variable(tname));
                            }
                        }
                        expanded.push(Statement::Let {
                            name: name.clone(),
                            ty: ty.clone(),
                            value: Expr::Unary {
                                operator: "await".into(),
                                operand: Box::new(Expr::Call {
                                    callee: Box::new(Expr::Variable(callee)),
                                    arguments: tmp_args,
                                }),
                            },
                        });
                        expanded.extend_from_slice(rest);
                        return self.guard_sync_stmts(&expanded, sink);
                    }
                    if let Some(t) = ty.clone().or_else(|| self.hints.ty(value, None)) {
                        if name != "_" {
                            self.hints.locals.insert(name.clone(), t);
                        }
                    }
                    let saved = self.hints.locals.clone();
                    let mut then_body = vec![stmts[0].clone()];
                    if !rest.is_empty() {
                        then_body.extend(self.guard_sync_stmts(rest, sink)?);
                    }
                    self.hints.locals = saved;
                    let else_body = self.build_await_fault_else(sink);
                    return Ok(vec![Statement::If {
                        condition: Expr::Boolean(true),
                        then_body,
                        else_body,
                    }]);
                }
                if let Expr::Case { scrutinee, arms } = bare(value) {
                    if has_await(value) {
                        let mut expanded = Vec::new();
                        if name == "_" {
                            expanded.push(Statement::Match {
                                scrutinee: (**scrutinee).clone(),
                                arms: arms.clone(),
                            });
                        } else {
                            let cty = ty
                                .clone()
                                .or_else(|| self.hints.ty(value, None))
                                .ok_or_else(|| Error(format!("cannot infer async case local `{name}` type")))?;
                            let cslot = self.fresh("cslot");
                            let vec_ty = Type { name: "Vec".into(), arguments: vec![cty.clone()] };
                            self.hints.locals.insert(cslot.clone(), vec_ty.clone());
                            expanded.push(Statement::Let {
                                name: cslot.clone(),
                                ty: Some(vec_ty),
                                value: Expr::Call {
                                    callee: Box::new(Expr::Variable("vec_new".into())),
                                    arguments: Vec::new(),
                                },
                            });
                            let mut match_st = vec![Statement::Match {
                                scrutinee: (**scrutinee).clone(),
                                arms: arms.clone(),
                            }];
                            self.assign_tail_to_slot(&mut match_st, &cslot);
                            expanded.extend(match_st);
                            expanded.push(Statement::Let {
                                name: name.clone(),
                                ty: Some(cty),
                                value: Expr::Index {
                                    base: Box::new(Expr::Variable(cslot)),
                                    index: Box::new(Expr::UnsignedInteger(0)),
                                },
                            });
                        }
                        expanded.extend_from_slice(rest);
                        return self.guard_sync_stmts(&expanded, sink);
                    }
                }
                if inputs::needs_expression(value) {
                    let (mut expanded, next_val) =
                        inputs::hoist_expr_for_try(&self.hints, value, ty.as_ref(), &mut self.ordinal)?;
                    expanded.push(Statement::Let {
                        name: name.clone(),
                        ty: ty.clone(),
                        value: next_val,
                    });
                    expanded.extend_from_slice(rest);
                    return self.guard_sync_stmts(&expanded, sink);
                }
                if let Some(t) = ty.clone().or_else(|| self.hints.ty(value, None)) {
                    self.hints.locals.insert(name.clone(), t);
                }
                head_out.push(stmts[0].clone());
                can_continue_faulted = false;
            }
            Statement::Expr(value) => {
                if let Some((callee, args)) = await_call(value)? {
                    if args.iter().any(|a| !is_infallible_sync_expr(a)) {
                        let arg_hints = self.hints.arguments(&callee, None, &args);
                        let mut expanded = Vec::new();
                        let mut tmp_args = Vec::with_capacity(args.len());
                        for (idx, a) in args.into_iter().enumerate() {
                            if is_infallible_sync_expr(&a) {
                                tmp_args.push(a);
                            } else {
                                let expected = arg_hints.get(idx).and_then(Option::as_ref);
                                let aty = self.hints.ty(&a, expected);
                                let tname = self.fresh("aarg");
                                if let Some(ref t) = aty {
                                    self.hints.locals.insert(tname.clone(), t.clone());
                                }
                                expanded.push(Statement::Let { name: tname.clone(), ty: aty, value: a });
                                tmp_args.push(Expr::Variable(tname));
                            }
                        }
                        expanded.push(Statement::Expr(Expr::Unary {
                            operator: "await".into(),
                            operand: Box::new(Expr::Call {
                                callee: Box::new(Expr::Variable(callee)),
                                arguments: tmp_args,
                            }),
                        }));
                        expanded.extend_from_slice(rest);
                        return self.guard_sync_stmts(&expanded, sink);
                    }
                    let saved = self.hints.locals.clone();
                    let mut then_body = vec![stmts[0].clone()];
                    if !rest.is_empty() {
                        then_body.extend(self.guard_sync_stmts(rest, sink)?);
                    }
                    self.hints.locals = saved;
                    let else_body = self.build_await_fault_else(sink);
                    return Ok(vec![Statement::If {
                        condition: Expr::Boolean(true),
                        then_body,
                        else_body,
                    }]);
                }
                if let Expr::Case { scrutinee, arms } = bare(value) {
                    if has_await(value) {
                        let mut expanded = vec![Statement::Match {
                            scrutinee: (**scrutinee).clone(),
                            arms: arms.clone(),
                        }];
                        expanded.extend_from_slice(rest);
                        return self.guard_sync_stmts(&expanded, sink);
                    }
                }
                if inputs::needs_expression(value) {
                    let (mut expanded, next_val) =
                        inputs::hoist_expr_for_try(&self.hints, value, None, &mut self.ordinal)?;
                    expanded.push(Statement::Expr(next_val));
                    expanded.extend_from_slice(rest);
                    return self.guard_sync_stmts(&expanded, sink);
                }
                head_out.push(stmts[0].clone());
                can_continue_faulted = false;
            }
            Statement::If { condition, then_body, else_body } => {
                if !is_infallible_sync_expr(condition) {
                    let cname = self.fresh("icond");
                    let mut expanded = vec![
                        Statement::Let {
                            name: cname.clone(),
                            ty: Some(hints::plain("bool")),
                            value: condition.clone(),
                        },
                        Statement::If {
                            condition: Expr::Variable(cname),
                            then_body: then_body.clone(),
                            else_body: else_body.clone(),
                        },
                    ];
                    expanded.extend_from_slice(rest);
                    return self.guard_sync_stmts(&expanded, sink);
                }
                let saved = self.hints.locals.clone();
                let tb = self.guard_sync_stmts(then_body, sink)?;
                self.hints.locals = saved.clone();
                let eb = self.guard_sync_stmts(else_body, sink)?;
                self.hints.locals = saved;
                head_out.push(Statement::If {
                    condition: condition.clone(),
                    then_body: tb,
                    else_body: eb,
                });
            }
            Statement::While { condition, body } => {
                let saved = self.hints.locals.clone();
                if has_await(condition) {
                    let cname = self.fresh("wcond");
                    let mut loop_body = vec![
                        Statement::Let {
                            name: cname.clone(),
                            ty: Some(hints::plain("bool")),
                            value: condition.clone(),
                        },
                        Statement::If {
                            condition: Expr::Unary {
                                operator: "!".into(),
                                operand: Box::new(Expr::Variable(cname)),
                            },
                            then_body: vec![Statement::Break],
                            else_body: Vec::new(),
                        },
                    ];
                    loop_body.extend_from_slice(body);
                    let wb = self.guard_sync_stmts(&loop_body, sink)?;
                    self.hints.locals = saved;
                    head_out.push(Statement::While {
                        condition: not_faulted(),
                        body: wb,
                    });
                } else {
                    let wb = self.guard_sync_stmts(body, sink)?;
                    self.hints.locals = saved;
                    let guarded_cond = Expr::Binary {
                        operator: "&&".into(),
                        left: Box::new(not_faulted()),
                        right: Box::new(condition.clone()),
                    };
                    head_out.push(Statement::While {
                        condition: guarded_cond,
                        body: wb,
                    });
                }
            }
            Statement::For { name, iterable, body } => {
                if !is_infallible_sync_expr(iterable) {
                    let it_ty = self.hints.ty(iterable, None);
                    let iname = self.fresh("fiter");
                    let mut expanded = vec![
                        Statement::Let { name: iname.clone(), ty: it_ty, value: iterable.clone() },
                        Statement::For { name: name.clone(), iterable: Expr::Variable(iname), body: body.clone() },
                    ];
                    expanded.extend_from_slice(rest);
                    return self.guard_sync_stmts(&expanded, sink);
                }
                let saved = self.hints.locals.clone();
                if let Some(elem_ty) = hints::child(self.hints.ty(iterable, None).as_ref(), 0) {
                    self.hints.locals.insert(name.clone(), elem_ty);
                }
                let mut fb = vec![Statement::If {
                    condition: Expr::Variable(sink.flag.clone()),
                    then_body: vec![Statement::Break],
                    else_body: Vec::new(),
                }];
                fb.extend(self.guard_sync_stmts(body, sink)?);
                self.hints.locals = saved;
                head_out.push(Statement::For {
                    name: name.clone(),
                    iterable: iterable.clone(),
                    body: fb,
                });
            }
            Statement::Block(b) => {
                let saved = self.hints.locals.clone();
                let gb = self.guard_sync_stmts(b, sink)?;
                self.hints.locals = saved;
                head_out.push(Statement::Block(gb));
            }
            Statement::Match { scrutinee, arms } => {
                if !is_infallible_sync_expr(scrutinee) {
                    let sty = self.hints.ty(scrutinee, None);
                    let sname = self.fresh("mscrut");
                    let mut expanded = vec![
                        Statement::Let { name: sname.clone(), ty: sty, value: scrutinee.clone() },
                        Statement::Match { scrutinee: Expr::Variable(sname), arms: arms.clone() },
                    ];
                    expanded.extend_from_slice(rest);
                    return self.guard_sync_stmts(&expanded, sink);
                }
                let scrut_ty = self.hints.ty(scrutinee, None);
                let saved = self.hints.locals.clone();
                let mut new_arms = Vec::with_capacity(arms.len());
                for arm in arms {
                    self.hints.locals = saved.clone();
                    if let Some(ref sty) = scrut_ty {
                        if let Ok(Some(param)) = matching::binding(sty, &arm.pattern, &self.hints.program.types) {
                            self.hints.locals.insert(param.name, param.ty);
                        }
                    }
                    let gb = self.guard_sync_stmts(&arm.body, sink)?;
                    new_arms.push(ast::MatchArm {
                        pattern: arm.pattern.clone(),
                        body: gb,
                    });
                }
                self.hints.locals = saved;
                head_out.push(Statement::Match {
                    scrutinee: scrutinee.clone(),
                    arms: new_arms,
                });
            }
            Statement::Return(Some(val)) if !is_infallible_sync_expr(val) => {
                let rty = self.hints.result.clone();
                let rname = self.fresh("rval");
                let mut expanded = vec![
                    Statement::Let { name: rname.clone(), ty: rty, value: val.clone() },
                    Statement::Return(Some(Expr::Variable(rname))),
                ];
                expanded.extend_from_slice(rest);
                return self.guard_sync_stmts(&expanded, sink);
            }
            Statement::Return(_) | Statement::Break | Statement::Continue => {
                head_out.push(stmts[0].clone());
                return Ok(head_out);
            }
        }

        if rest.is_empty() {
            return Ok(head_out);
        }
        let rest_guarded = self.guard_sync_stmts(rest, sink)?;
        if can_continue_faulted {
            head_out.push(Statement::If {
                condition: not_faulted(),
                then_body: rest_guarded,
                else_body: Vec::new(),
            });
        } else {
            head_out.extend(rest_guarded);
        }
        Ok(head_out)
    }

    fn rewrite_expr(&mut self, expr: &Expr, pre: &mut Vec<Statement>, expected: Option<&Type>) -> Result<Expr> {
        match expr {
            Expr::Group(inner) => Ok(Expr::Group(Box::new(self.rewrite_expr(inner, pre, expected)?))),
            Expr::Typed { ty, expression } => Ok(Expr::Typed {
                ty: ty.clone(),
                expression: Box::new(self.rewrite_expr(expression, pre, Some(ty))?),
            }),
            Expr::Unary { operator, operand } if operator == "try" && self.try_depth > 0 => {
                let inner = self.rewrite_expr(operand, pre, None)?;
                let is_opt = self.hints.result.as_ref().is_some_and(|t| t.name == "Option");
                let ok_var = self.fresh("qok");
                let err_var = self.fresh("qerr");
                let arms = if is_opt {
                    let fail_body = vec![Statement::Return(Some(Expr::Call {
                        callee: Box::new(Expr::Variable("None".into())),
                        arguments: Vec::new(),
                    }))];
                    vec![
                        ast::MatchArm {
                            pattern: ast::Pattern::Variant { name: "Some".into(), binding: Some(ok_var.clone()) },
                            body: vec![Statement::Expr(Expr::Variable(ok_var))],
                        },
                        ast::MatchArm {
                            pattern: ast::Pattern::Variant { name: "None".into(), binding: None },
                            body: fail_body,
                        },
                    ]
                } else {
                    let fail_body = vec![Statement::Return(Some(Expr::Call {
                        callee: Box::new(Expr::Variable("Err".into())),
                        arguments: vec![Expr::Variable(err_var.clone())],
                    }))];
                    vec![
                        ast::MatchArm {
                            pattern: ast::Pattern::Variant { name: "Ok".into(), binding: Some(ok_var.clone()) },
                            body: vec![Statement::Expr(Expr::Variable(ok_var))],
                        },
                        ast::MatchArm {
                            pattern: ast::Pattern::Variant { name: "Err".into(), binding: Some(err_var) },
                            body: fail_body,
                        },
                    ]
                };
                Ok(Expr::Case { scrutinee: Box::new(inner), arms })
            }
            Expr::Unary { operator, operand } => Ok(Expr::Unary {
                operator: operator.clone(),
                operand: Box::new(self.rewrite_expr(operand, pre, None)?),
            }),
            Expr::Binary { operator, left, right } => Ok(Expr::Binary {
                operator: operator.clone(),
                left: Box::new(self.rewrite_expr(left, pre, None)?),
                right: Box::new(self.rewrite_expr(right, pre, None)?),
            }),
            Expr::Call { callee, arguments } => {
                let c = self.rewrite_expr(callee, pre, None)?;
                let mut args = Vec::with_capacity(arguments.len());
                for a in arguments {
                    args.push(self.rewrite_expr(a, pre, None)?);
                }
                Ok(Expr::Call { callee: Box::new(c), arguments: args })
            }
            Expr::Field { base, name } => Ok(Expr::Field {
                base: Box::new(self.rewrite_expr(base, pre, None)?),
                name: name.clone(),
            }),
            Expr::Index { base, index } => Ok(Expr::Index {
                base: Box::new(self.rewrite_expr(base, pre, None)?),
                index: Box::new(self.rewrite_expr(index, pre, None)?),
            }),
            Expr::Slice { base, start, end } => Ok(Expr::Slice {
                base: Box::new(self.rewrite_expr(base, pre, None)?),
                start: start.as_ref().map(|s| self.rewrite_expr(s, pre, None).map(Box::new)).transpose()?,
                end: end.as_ref().map(|e| self.rewrite_expr(e, pre, None).map(Box::new)).transpose()?,
            }),
            Expr::Record { name, fields } => {
                let mut out = Vec::with_capacity(fields.len());
                for (k, v) in fields {
                    out.push((k.clone(), self.rewrite_expr(v, pre, None)?));
                }
                Ok(Expr::Record { name: name.clone(), fields: out })
            }
            Expr::Array(vs) => Ok(Expr::Array(vs.iter().map(|v| self.rewrite_expr(v, pre, None)).collect::<Result<_>>()?)),
            Expr::BinaryLiteral(vs) => Ok(Expr::BinaryLiteral(vs.iter().map(|v| self.rewrite_expr(v, pre, None)).collect::<Result<_>>()?)),
            Expr::MapLiteral(kvs) => {
                let mut out = Vec::with_capacity(kvs.len());
                for (k, v) in kvs {
                    out.push((self.rewrite_expr(k, pre, None)?, self.rewrite_expr(v, pre, None)?));
                }
                Ok(Expr::MapLiteral(out))
            }
            Expr::Case { scrutinee, arms } => {
                let s = self.rewrite_expr(scrutinee, pre, None)?;
                let scrut_ty = self.hints.ty(&s, None);
                let mut new_arms = Vec::with_capacity(arms.len());
                for arm in arms {
                    let saved = self.hints.locals.clone();
                    if let Some(ref sty) = scrut_ty {
                        if let Ok(Some(param)) = matching::binding(sty, &arm.pattern, &self.hints.program.types) {
                            self.hints.locals.insert(param.name, param.ty);
                        }
                    }
                    let body = self.rewrite_block(&arm.body)?;
                    self.hints.locals = saved;
                    new_arms.push(ast::MatchArm { pattern: arm.pattern.clone(), body });
                }
                Ok(Expr::Case { scrutinee: Box::new(s), arms: new_arms })
            }
            Expr::Try(t) if try_needs_async_desugar(t) => {
                let ty = expected.cloned().or_else(|| self.hints.ty(expr, None))
                    .ok_or_else(|| Error("async try expression requires an inferable result type".into()))?;
                if ty.name == ast::VOID_TYPE {
                    let stmts = self.desugar_try_stmt(t, None)?;
                    pre.extend(stmts);
                    return Ok(Expr::Boolean(false));
                }
                let slot_var = self.fresh("try_val");
                let vec_ty = Type { name: "Vec".into(), arguments: vec![ty] };
                self.hints.locals.insert(slot_var.clone(), vec_ty.clone());
                pre.push(Statement::Let {
                    name: slot_var.clone(),
                    ty: Some(vec_ty),
                    value: Expr::Call { callee: Box::new(Expr::Variable("vec_new".into())), arguments: Vec::new() },
                });
                let stmts = self.desugar_try_stmt(t, Some(&slot_var))?;
                pre.extend(stmts);
                Ok(Expr::Index {
                    base: Box::new(Expr::Variable(slot_var)),
                    index: Box::new(Expr::UnsignedInteger(0)),
                })
            }
            other => Ok(other.clone()),
        }
    }

    fn assign_tail_to_slot(&mut self, stmts: &mut Vec<Statement>, slot_var: &str) {
        let slot_elem_ty = self
            .hints
            .locals
            .get(slot_var)
            .and_then(|t| t.arguments.first())
            .cloned();
        if let Some(Statement::Expr(Expr::Case { scrutinee, arms })) = stmts.last().cloned() {
            *stmts.last_mut().unwrap() = Statement::Match {
                scrutinee: *scrutinee,
                arms,
            };
        }
        let mut push_after: Option<Statement> = None;
        if let Some(last) = stmts.last_mut() {
            match last {
                Statement::Match { arms, .. } => {
                    for arm in arms {
                        self.assign_tail_to_slot(&mut arm.body, slot_var);
                    }
                }
                Statement::If { then_body, else_body, .. } => {
                    self.assign_tail_to_slot(then_body, slot_var);
                    self.assign_tail_to_slot(else_body, slot_var);
                }
                Statement::Block(b) => self.assign_tail_to_slot(b, slot_var),
                Statement::Expr(e) => {
                    let is_div = matches!(
                        bare(e),
                        Expr::Call { callee, .. } if matches!(bare(callee), Expr::Variable(n) if ast::is_diverging_exception_intrinsic(n))
                    );
                    if !is_div {
                        let val = e.clone();
                        if has_await(&val) {
                            let tmp = self.fresh("tslot");
                            let vty = slot_elem_ty.or_else(|| self.hints.ty(&val, None));
                            if let Some(ref t) = vty {
                                self.hints.locals.insert(tmp.clone(), t.clone());
                            }
                            *last = Statement::Let {
                                name: tmp.clone(),
                                ty: vty,
                                value: val,
                            };
                            push_after = Some(Statement::Expr(Expr::Call {
                                callee: Box::new(Expr::Variable("vec_push".into())),
                                arguments: vec![Expr::Variable(slot_var.into()), Expr::Variable(tmp)],
                            }));
                        } else {
                            *last = Statement::Expr(Expr::Call {
                                callee: Box::new(Expr::Variable("vec_push".into())),
                                arguments: vec![Expr::Variable(slot_var.into()), val],
                            });
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(st) = push_after {
            stmts.push(st);
        }
    }

    fn make_fault_only_catch(c_var: String, sync_after: &[Statement]) -> (String, bool, Box<Expr>) {
        let mut c_body = sync_after.to_vec();
        c_body.push(Statement::Expr(Expr::Call {
            callee: Box::new(Expr::Variable(ast::RETHROW_INTRINSIC.into())),
            arguments: Vec::new(),
        }));
        let catch_case = Expr::Case {
            scrutinee: Box::new(Expr::Boolean(true)),
            arms: vec![ast::MatchArm {
                pattern: ast::Pattern::Wildcard,
                body: c_body,
            }],
        };
        (c_var, false, Box::new(catch_case))
    }

    fn attach_sync_fault_after(&mut self, stmts: Vec<Statement>, sync_after: &[Statement]) -> Vec<Statement> {
        let mut out = Vec::with_capacity(stmts.len());
        let mut sync_chunk: Vec<Statement> = Vec::new();
        let flush = |this: &mut Self, chunk: &mut Vec<Statement>, dst: &mut Vec<Statement>| {
            if chunk.is_empty() {
                return;
            }
            let body = std::mem::take(chunk);
            let can_simply_pass = body.iter().all(|s| match s {
                Statement::Let { value, .. } | Statement::Expr(value) => is_infallible_sync_expr(value),
                _ => false,
            });
            let binds_outer = body.iter().any(|s| matches!(s, Statement::Let { name, .. } if name != "_"));
            if can_simply_pass || binds_outer {
                for s in body {
                    match s {
                        Statement::Let { name, ty, value } if !is_infallible_sync_expr(&value) => {
                            let cv = this.fresh("fa");
                            dst.push(Statement::Let {
                                name,
                                ty,
                                value: Expr::Try(Box::new(ast::TryCatchExpr {
                                    body: vec![Statement::Expr(value)],
                                    of_matcher: None,
                                    catch_matcher: Some(Self::make_fault_only_catch(cv, sync_after)),
                                    after_body: Vec::new(),
                                })),
                            });
                        }
                        other => dst.push(other),
                    }
                }
            } else {
                let cv = this.fresh("fa");
                dst.push(Statement::Expr(Expr::Try(Box::new(ast::TryCatchExpr {
                    body,
                    of_matcher: None,
                    catch_matcher: Some(Self::make_fault_only_catch(cv, sync_after)),
                    after_body: Vec::new(),
                }))));
            }
        };
        for st in stmts {
            if is_sync_non_escaping(&st) {
                sync_chunk.push(st);
            } else {
                flush(self, &mut sync_chunk, &mut out);
                let mapped = match st {
                    Statement::Block(b) => Statement::Block(self.attach_sync_fault_after(b, sync_after)),
                    Statement::If { condition, then_body, else_body } => Statement::If {
                        condition,
                        then_body: self.attach_sync_fault_after(then_body, sync_after),
                        else_body: self.attach_sync_fault_after(else_body, sync_after),
                    },
                    Statement::While { condition, body } => Statement::While {
                        condition,
                        body: self.attach_sync_fault_after(body, sync_after),
                    },
                    Statement::For { name, iterable, body } => Statement::For {
                        name,
                        iterable,
                        body: self.attach_sync_fault_after(body, sync_after),
                    },
                    Statement::Match { scrutinee, arms } => Statement::Match {
                        scrutinee,
                        arms: arms
                            .into_iter()
                            .map(|a| ast::MatchArm {
                                pattern: a.pattern,
                                body: self.attach_sync_fault_after(a.body, sync_after),
                            })
                            .collect(),
                    },
                    other => other,
                };
                out.push(mapped);
            }
        }
        flush(self, &mut sync_chunk, &mut out);
        out
    }

    fn desugar_try_stmt(&mut self, t: &ast::TryCatchExpr, slot_var: Option<&str>) -> Result<Vec<Statement>> {
        let has_after = !t.after_body.is_empty();
        let has_catch = t.catch_matcher.is_some();
        let has_trace = t.catch_matcher.as_ref().is_some_and(|(_, ht, _)| *ht);

        let mut after_clean = Vec::new();
        if has_after {
            let saved = self.hints.locals.clone();
            after_clean = self.rewrite_block(&t.after_body)?;
            self.hints.locals = saved;
        }

        // Pure `after` / `defer` (`of_matcher.is_none() && !has_catch`): keep linear CFG
        // (`0` synthetic `SegmentExit::Branch` / `VecNew`) when synchronous or when preserving
        // single-segment sync loops with outlined `?` exits.
        let sync_after = !after_clean.iter().any(statement_await);
        if !has_catch
            && t.of_matcher.is_none()
            && (!has_after
                || (!t.body.iter().any(statement_await)
                    && (sync_after || block_has_sync_loop_with_return(&t.body))))
        {
            let saved_locals = self.hints.locals.clone();
            self.try_depth += usize::from(has_after);
            let mut body_stmts = self.rewrite_block(&t.body)?;
            self.try_depth -= usize::from(has_after);
            self.hints.locals = saved_locals;
            if let Some(sv) = slot_var {
                self.assign_tail_to_slot(&mut body_stmts, sv);
            }
            if has_after {
                if sync_after {
                    body_stmts = self.attach_sync_fault_after(body_stmts, &after_clean);
                }
                body_stmts = self.inject_after_before_exits(&body_stmts, &after_clean, 0);
                let terminates = block_always_returns_or_diverges(&body_stmts);
                if !terminates {
                    body_stmts.extend(after_clean);
                }
            }
            return Ok(body_stmts);
        }

        let mut out = Vec::new();
        let saved_locals = self.hints.locals.clone();
        self.try_depth += usize::from(has_after);
        let mut body_stmts = self.rewrite_block(&t.body)?;
        self.try_depth -= usize::from(has_after);
        let body_tail_ty = body_stmts.last().and_then(|st| match st {
            Statement::Expr(e) => self.hints.ty(e, None),
            _ => None,
        });
        self.hints.locals = saved_locals.clone();

        // Allocate body fault tracking state
        let body_flag = self.fresh("bfault");
        let body_cls = self.fresh("bcls");
        let body_rsn = self.fresh("brsn");
        let body_tr = has_trace.then(|| self.fresh("btr"));
        out.push(Statement::Let {
            name: body_flag.clone(),
            ty: Some(hints::plain("bool")),
            value: Expr::Boolean(false),
        });
        out.push(Statement::Let {
            name: body_cls.clone(),
            ty: Some(hints::plain("atom")),
            value: Expr::Atom("error".into()),
        });
        out.push(Statement::Let {
            name: body_rsn.clone(),
            ty: Some(hints::plain("atom")),
            value: Expr::Atom("undef".into()),
        });
        if let Some(ref tr_v) = body_tr {
            out.push(Statement::Let {
                name: tr_v.clone(),
                ty: Some(hints::plain("String")),
                value: Expr::String(String::new()),
            });
            self.hints.locals.insert(tr_v.clone(), hints::plain("String"));
        }
        self.hints.locals.insert(body_flag.clone(), hints::plain("bool"));
        self.hints.locals.insert(body_cls.clone(), hints::plain("atom"));
        self.hints.locals.insert(body_rsn.clone(), hints::plain("atom"));

        let body_sink = FaultSink {
            flag: body_flag.clone(),
            cls: body_cls.clone(),
            rsn: body_rsn.clone(),
            trace: body_tr.clone(),
        };

        // Optional `after` pending-fault state (captures unhandled faults from body, `of`, or `catch` so `after` runs first!)
        let after_sink = if has_after {
            let p_flag = self.fresh("pfault");
            let p_cls = self.fresh("pcls");
            let p_rsn = self.fresh("prsn");
            out.push(Statement::Let {
                name: p_flag.clone(),
                ty: Some(hints::plain("bool")),
                value: Expr::Boolean(false),
            });
            out.push(Statement::Let {
                name: p_cls.clone(),
                ty: Some(hints::plain("atom")),
                value: Expr::Atom("error".into()),
            });
            out.push(Statement::Let {
                name: p_rsn.clone(),
                ty: Some(hints::plain("atom")),
                value: Expr::Atom("undef".into()),
            });
            self.hints.locals.insert(p_flag.clone(), hints::plain("bool"));
            self.hints.locals.insert(p_cls.clone(), hints::plain("atom"));
            self.hints.locals.insert(p_rsn.clone(), hints::plain("atom"));
            Some(FaultSink {
                flag: p_flag,
                cls: p_cls,
                rsn: p_rsn,
                trace: None,
            })
        } else {
            None
        };

        // Optional `of` result carrier
        let of_slot = if t.of_matcher.is_some() {
            let bt = body_tail_ty.clone().unwrap_or_else(|| hints::plain(ast::VOID_TYPE));
            if bt.name != ast::VOID_TYPE {
                let sv = self.fresh("of_val");
                let vec_ty = Type { name: "Vec".into(), arguments: vec![bt.clone()] };
                out.push(Statement::Let {
                    name: sv.clone(),
                    ty: Some(vec_ty.clone()),
                    value: Expr::Call { callee: Box::new(Expr::Variable("vec_new".into())), arguments: Vec::new() },
                });
                self.hints.locals.insert(sv.clone(), vec_ty);
                self.assign_tail_to_slot(&mut body_stmts, &sv);
                Some((sv, bt))
            } else {
                None
            }
        } else {
            if let Some(sv) = slot_var {
                self.assign_tail_to_slot(&mut body_stmts, sv);
            }
            None
        };

        // Guard synchronous chunks inside `t.body`, then inject THIS `try`'s `after_clean`
        // on normal early exits (`return` / `break` / `continue`) OUTSIDE `body_sink`!
        let body_env_before = self.hints.locals.clone();
        let mut guarded_body = self.guard_sync_stmts(&body_stmts, &body_sink)?;
        if has_after {
            guarded_body = self.inject_after_before_exits(&guarded_body, &after_clean, 0);
        }
        self.hints.locals = body_env_before.clone();
        out.push(Statement::Block(guarded_body));

        // Build `when_faulted` branch (`catch` or propagate to `after_sink`)
        let when_faulted: Vec<Statement> = if let Some((c_var, ht, catch_e)) = &t.catch_matcher {
            let arity = if *ht { 3 } else { 2 };
            let tup_ty = Type {
                name: ast::TUPLE_TYPE.into(),
                arguments: if *ht {
                    vec![hints::plain("atom"), hints::plain("atom"), hints::plain("String")]
                } else {
                    vec![hints::plain("atom"), hints::plain("atom")]
                },
            };
            let mut fields = vec![
                (ast::tuple_field(arity, 0), Expr::Variable(body_cls.clone())),
                (ast::tuple_field(arity, 1), Expr::Variable(body_rsn.clone())),
            ];
            if *ht {
                let tr_var = body_tr.clone().unwrap();
                fields.push((ast::tuple_field(3, 2), Expr::Variable(tr_var)));
            }
            self.hints.locals.insert(c_var.clone(), tup_ty.clone());
            let mut catch_copy = (**catch_e).clone();
            rewrite_rethrow_in_expr(&mut catch_copy, &body_cls, &body_rsn);
            let mut pre = Vec::new();
            self.try_depth += usize::from(has_after);
            let rw_catch = self.rewrite_expr(&catch_copy, &mut pre, None)?;
            self.try_depth -= usize::from(has_after);
            let mut c_stmts = vec![Statement::Let {
                name: c_var.clone(),
                ty: Some(tup_ty),
                value: Expr::Record { name: ast::TUPLE_TYPE.into(), fields },
            }];
            c_stmts.extend(pre);
            let mut c_tail = vec![Statement::Expr(rw_catch)];
            if let Some(sv) = slot_var {
                self.assign_tail_to_slot(&mut c_tail, sv);
            } else if let Some(Statement::Expr(Expr::Case { scrutinee, arms })) = c_tail.first() {
                c_tail = vec![Statement::Match { scrutinee: (**scrutinee).clone(), arms: arms.clone() }];
            }
            c_stmts.extend(c_tail);
            let mut res = if let Some(ref asink) = after_sink {
                self.guard_sync_stmts(&c_stmts, asink)?
            } else {
                c_stmts
            };
            if has_after {
                res = self.inject_after_before_exits(&res, &after_clean, 0);
            }
            self.hints.locals = body_env_before.clone();
            res
        } else if let Some(ref asink) = after_sink {
            vec![
                Statement::Expr(Expr::Binary {
                    operator: "=".into(),
                    left: Box::new(Expr::Variable(asink.flag.clone())),
                    right: Box::new(Expr::Boolean(true)),
                }),
                Statement::Expr(Expr::Binary {
                    operator: "=".into(),
                    left: Box::new(Expr::Variable(asink.cls.clone())),
                    right: Box::new(Expr::Variable(body_cls.clone())),
                }),
                Statement::Expr(Expr::Binary {
                    operator: "=".into(),
                    left: Box::new(Expr::Variable(asink.rsn.clone())),
                    right: Box::new(Expr::Variable(body_rsn.clone())),
                }),
            ]
        } else {
            Vec::new()
        };

        // Build `when_ok` branch (`of` matcher, whose faults skip sibling `catch` and route to `after_sink`!)
        let when_ok: Vec<Statement> = if let Some((scrut_var, of_e)) = &t.of_matcher {
            let mut inner = Vec::new();
            if let Some((sv, bt)) = of_slot {
                inner.push(Statement::Let {
                    name: scrut_var.clone(),
                    ty: Some(bt.clone()),
                    value: Expr::Index {
                        base: Box::new(Expr::Variable(sv)),
                        index: Box::new(Expr::UnsignedInteger(0)),
                    },
                });
                self.hints.locals.insert(scrut_var.clone(), bt);
            }
            let mut pre = Vec::new();
            self.try_depth += usize::from(has_after);
            let rw_of = self.rewrite_expr(of_e, &mut pre, None)?;
            self.try_depth -= usize::from(has_after);
            inner.extend(pre);
            let mut of_tail = vec![Statement::Expr(rw_of)];
            if let Some(sv) = slot_var {
                self.assign_tail_to_slot(&mut of_tail, sv);
            } else if let Some(Statement::Expr(Expr::Case { scrutinee, arms })) = of_tail.first() {
                of_tail = vec![Statement::Match { scrutinee: (**scrutinee).clone(), arms: arms.clone() }];
            }
            inner.extend(of_tail);
            let mut res = if let Some(ref asink) = after_sink {
                self.guard_sync_stmts(&inner, asink)?
            } else {
                inner
            };
            if has_after {
                res = self.inject_after_before_exits(&res, &after_clean, 0);
            }
            self.hints.locals = body_env_before.clone();
            res
        } else {
            Vec::new()
        };

        if !when_faulted.is_empty() || !when_ok.is_empty() {
            let _ = has_catch;
            out.push(Statement::If {
                condition: Expr::Variable(body_flag),
                then_body: when_faulted,
                else_body: when_ok,
            });
        }

        if has_after {
            out.extend(after_clean);
            if let Some(asink) = after_sink {
                let raise_stmt = Statement::Expr(Expr::Call {
                    callee: Box::new(Expr::Variable("raise".into())),
                    arguments: vec![Expr::Variable(asink.cls), Expr::Variable(asink.rsn)],
                });
                if !has_catch && t.of_matcher.is_none() && block_always_returns_or_diverges(&t.body) {
                    out.push(raise_stmt);
                } else {
                    out.push(Statement::If {
                        condition: Expr::Variable(asink.flag),
                        then_body: vec![raise_stmt],
                        else_body: Vec::new(),
                    });
                }
            }
        }
        self.hints.locals = saved_locals;
        Ok(out)
    }

    fn rewrite_block(&mut self, stmts: &[Statement]) -> Result<Vec<Statement>> {
        let mut out = Vec::with_capacity(stmts.len());
        for (idx, st) in stmts.iter().enumerate() {
            let is_last = idx + 1 == stmts.len();
            match st {
                Statement::Expr(Expr::Try(t)) if try_needs_async_desugar(t) => {
                    out.extend(self.desugar_try_stmt(t, None)?);
                }
                Statement::Let { name, ty: _, value: Expr::Try(t) }
                    if name == "_" && try_needs_async_desugar(t) =>
                {
                    out.extend(self.desugar_try_stmt(t, None)?);
                }
                Statement::Let { name, ty, value } => {
                    let mut pre = Vec::new();
                    let v = self.rewrite_expr(value, &mut pre, ty.as_ref())?;
                    out.extend(pre);
                    let inferred = ty.clone().or_else(|| self.hints.ty(&v, None));
                    if let Some(t) = &inferred {
                        self.hints.locals.insert(name.clone(), t.clone());
                    }
                    out.push(Statement::Let { name: name.clone(), ty: ty.clone(), value: v });
                }
                Statement::Expr(e) => {
                    let mut pre = Vec::new();
                    let v = self.rewrite_expr(e, &mut pre, None)?;
                    out.extend(pre);
                    out.push(Statement::Expr(v));
                    let _ = is_last;
                }
                Statement::Return(val) => {
                    if let Some(e) = val {
                        let mut pre = Vec::new();
                        let r_ty = self.hints.result.clone();
                        let v = self.rewrite_expr(e, &mut pre, r_ty.as_ref())?;
                        out.extend(pre);
                        out.push(Statement::Return(Some(v)));
                    } else {
                        out.push(Statement::Return(None));
                    }
                }
                Statement::Break => {
                    out.push(Statement::Break);
                }
                Statement::Continue => {
                    out.push(Statement::Continue);
                }
                Statement::Block(b) => {
                    let saved = self.hints.locals.clone();
                    let rb = self.rewrite_block(b)?;
                    self.hints.locals = saved;
                    out.push(Statement::Block(rb));
                }
                Statement::If { condition, then_body, else_body } => {
                    let mut pre = Vec::new();
                    let c = self.rewrite_expr(condition, &mut pre, Some(&hints::plain("bool")))?;
                    out.extend(pre);
                    let saved = self.hints.locals.clone();
                    let tb = self.rewrite_block(then_body)?;
                    self.hints.locals = saved.clone();
                    let eb = self.rewrite_block(else_body)?;
                    self.hints.locals = saved;
                    out.push(Statement::If { condition: c, then_body: tb, else_body: eb });
                }
                Statement::While { condition, body } => {
                    let mut pre = Vec::new();
                    let c = self.rewrite_expr(condition, &mut pre, Some(&hints::plain("bool")))?;
                    out.extend(pre);
                    let saved = self.hints.locals.clone();
                    let wb = self.rewrite_block(body)?;
                    self.hints.locals = saved;
                    out.push(Statement::While { condition: c, body: wb });
                }
                Statement::For { name, iterable, body } => {
                    let mut pre = Vec::new();
                    let it = self.rewrite_expr(iterable, &mut pre, None)?;
                    out.extend(pre);
                    let saved = self.hints.locals.clone();
                    if let Some(elem_ty) = hints::child(self.hints.ty(&it, None).as_ref(), 0) {
                        self.hints.locals.insert(name.clone(), elem_ty);
                    }
                    let fb = self.rewrite_block(body)?;
                    self.hints.locals = saved;
                    out.push(Statement::For { name: name.clone(), iterable: it, body: fb });
                }
                Statement::Match { scrutinee, arms } => {
                    let mut pre = Vec::new();
                    let s = self.rewrite_expr(scrutinee, &mut pre, None)?;
                    out.extend(pre);
                    let scrut_ty = self.hints.ty(&s, None);
                    let saved = self.hints.locals.clone();
                    let mut new_arms = Vec::with_capacity(arms.len());
                    for arm in arms {
                        self.hints.locals = saved.clone();
                        if let Some(ref sty) = scrut_ty {
                            if let Ok(Some(param)) = matching::binding(sty, &arm.pattern, &self.hints.program.types) {
                                self.hints.locals.insert(param.name, param.ty);
                            }
                        }
                        let b = self.rewrite_block(&arm.body)?;
                        new_arms.push(ast::MatchArm { pattern: arm.pattern.clone(), body: b });
                    }
                    self.hints.locals = saved;
                    out.push(Statement::Match { scrutinee: s, arms: new_arms });
                }
            }
        }
        Ok(out)
    }
}

fn desugar_async_try_in_function(program: &ast::Program, func: &mut ast::Function) -> Result<()> {
    fn block_has_desugarable_try(stmts: &[Statement]) -> bool {
        ast::block_has_expression(stmts, &|e| matches!(e, Expr::Try(t) if try_needs_async_desugar(t)))
    }
    if !block_has_desugarable_try(&func.body) {
        return Ok(());
    }
    // Convert implicit tail expression into explicit Return(Some(tail)) before desugaring
    // so top-level `defer` runs AFTER evaluating the implicit tail return expression!
    fn make_tail_explicit_return(stmts: &mut [Statement]) {
        if let Some(last) = stmts.last_mut() {
            match last {
                Statement::Expr(Expr::Try(t)) if t.of_matcher.is_none() && t.catch_matcher.is_none() => {
                    make_tail_explicit_return(&mut t.body);
                }
                Statement::Block(inner) => make_tail_explicit_return(inner),
                Statement::If { then_body, else_body, .. } => {
                    make_tail_explicit_return(then_body);
                    make_tail_explicit_return(else_body);
                }
                Statement::Match { arms, .. } => {
                    for arm in arms {
                        make_tail_explicit_return(&mut arm.body);
                    }
                }
                Statement::Expr(tail) => {
                    let e = tail.clone();
                    *last = Statement::Return(Some(e));
                }
                _ => {}
            }
        }
    }
    if func.output.is_some() {
        make_tail_explicit_return(&mut func.body);
    }
    let mut pass = AsyncTryDesugar {
        hints: hints::Hints::new(program, func),
        try_depth: 0,
        ordinal: 0,
    };
    func.body = pass.rewrite_block(&func.body)?;
    Ok(())
}
