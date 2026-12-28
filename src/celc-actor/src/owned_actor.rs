//! Rich synchronous Actor lowering for the managed MIR interpreter only.
//!
//! Logical values cross the message/state boundary through ActorTypeContract;
//! native pointers and native continuation layouts are never serialized here.
//! This entry point does not extend the native Guest/stackless ABI. Concrete
//! ordinary helpers use closed-world resumable calls. Printing, suspension and
//! borrowing remain outside this synchronous Actor profile.
use std::collections::{HashMap, HashSet};
use celc_mir::nested::{self, Function as MirFunction, Op};
use celc_parser::{Actor, Expr, Function, Item, MatchArm, Parameter, Pattern, Program, Qualifier, Statement, TypeDecl};
use super::nested_contract::ActorTypeContract;
use super::CodegenError;

type Result<T> = std::result::Result<T, CodegenError>;
const PREFIX: &str = "__cel_actor_";
fn fail<T>(reason: impl Into<String>) -> Result<T> { Err(CodegenError(reason.into())) }
fn source_name(name: &str) -> Result<()> {
    if name == "state" || name.starts_with(PREFIX) {
        return fail("Actor VM source reserves state and __cel_actor_ identifiers");
    }
    Ok(())
}
fn pure_intrinsic(name: &str) -> bool {
    matches!(name, "Some"|"None"|"Ok"|"Err"|"clone"|"assert"|"throw"|"raise"|celc_parser::RETHROW_INTRINSIC|celc_parser::TRY_CLAUSE_INTRINSIC|"len"|
        "str_len"|"str_eq"|"str_concat"|"str_slice"|"str_clone"|
        "str_push"|"str_insert"|"str_remove_range"|"str_replace_range"|"str_truncate"|"str_clear"|
        "str_contains"|"str_starts_with"|"str_ends_with"|"str_find"|"str_is_empty"|
        "vec_new"|"vec_with_capacity"|"vec_from"|"vec_clone"|"vec_capacity"|"vec_is_empty"|
        "vec_push"|"vec_insert"|"vec_reserve"|"vec_clear"|"vec_pop"|"vec_remove"|
        "vec_extend"|"vec_truncate"|"vec_reverse"|"vec_swap"|
        "map_new"|"map_put"|"map_get"|"map_at"|"map_has"|"map_remove"|"map_clear"|"map_is_empty"|
        "binary_new"|"binary_push"|"binary_concat"|"binary_slice"|"binary_extend"|"binary_clear"|
        celc_parser::list_patterns::MATCH_INDEXED_ITEM|celc_parser::list_patterns::MATCH_INDEXED_TAIL|
        celc_parser::list_patterns::MATCH_UNWRAP)
}
fn mutator(name: &str) -> bool {
    matches!(name, "str_push"|"str_insert"|"str_remove_range"|"str_replace_range"|"str_truncate"|"str_clear"|
        "vec_push"|"vec_insert"|"vec_reserve"|"vec_clear"|"vec_pop"|"vec_remove"|
        "vec_extend"|"vec_truncate"|"vec_reverse"|"vec_swap"|
        "map_put"|"map_remove"|"map_clear"|"binary_push"|"binary_extend"|"binary_clear")
}

pub(crate) struct Rewrite {
    fields: HashMap<String, String>,
    constructors: HashSet<String>,
    helpers: HashSet<String>,
    async_mode:bool,
}
impl Rewrite {
    pub(crate) fn new(actor: &Actor, definitions: &[TypeDecl],helpers:&[Function]) -> Result<Self> {
        let mut fields = HashMap::new();
        for field in &actor.state {
            if fields.insert(field.name.clone(), format!("{PREFIX}field_{}", field.name)).is_some() {
                return fail("duplicate Actor VM state field");
            }
        }
        let constructors = definitions.iter().filter_map(|definition| match definition {
            TypeDecl::Enum(declaration) => Some(declaration), _ => None,
        }).flat_map(|declaration| declaration.variants.iter().map(|variant|
            format!("{}::{}", declaration.name, variant.name))).collect();
        Ok(Self { fields, constructors,helpers:helpers.iter().map(|helper|helper.name.clone()).collect(),async_mode:false })
    }
    /// State reads are independent value snapshots. A place traversal avoids
    /// inserting clones into assignment/mutation receivers so ordinary MIR
    /// Field/Index rebuilding writes back to the same private state root.
    fn expr(&self, expression: &Expr, place: bool, depth: usize) -> Result<Expr> {
        let _ = depth;
        if let Expr::Comprehension { qualifiers, .. } = expression {
            for qualifier in qualifiers {
                match qualifier {
                    Qualifier::Generate { name, .. }|Qualifier::BinaryGenerate { name, .. } => source_name(name)?,
                    Qualifier::MapGenerate { key, value, .. } => { source_name(key)?;source_name(value)?; }
                    Qualifier::Filter(_) => {},
                }
            }
        }
        if let Some(mapped) = celc_parser::comprehension::map_children(expression,
            &mut |child| self.expr(child, false, depth + 1))
        {
            if place { return fail("Actor VM mutation requires a stable local/state place"); }
            return mapped;
        }
        match expression {
            Expr::Field { base, name } if matches!(base.as_ref(), Expr::Variable(owner) if owner == "state") => {
                let name = self.fields.get(name).ok_or_else(|| CodegenError(format!("unknown Actor VM state field {name}")))?;
                let value = Expr::Variable(name.clone());
                if place { Ok(value) } else {
                    Ok(Expr::Call { callee: Box::new(Expr::Variable("clone".into())), arguments: vec![value] })
                }
            }
            Expr::Field { base, name } => Ok(Expr::Field {
                base: Box::new(self.expr(base, place, depth + 1)?), name: name.clone(),
            }),
            Expr::Index { base, index } => Ok(Expr::Index {
                base: Box::new(self.expr(base, place, depth + 1)?),
                index: Box::new(self.expr(index, false, depth + 1)?),
            }),
            Expr::Group(inner) => Ok(Expr::Group(Box::new(self.expr(inner, place, depth + 1)?))),
            Expr::Variable(name) => { source_name(name)?;Ok(expression.clone()) }
            _ if place => fail("Actor VM mutation requires a stable local/state place"),
            Expr::Case { scrutinee, arms } => Ok(Expr::Case {
                scrutinee: Box::new(self.expr(scrutinee, false, depth + 1)?),
                arms: self.arms(arms, depth + 1)?,
            }),
            Expr::Try(t) => Ok(Expr::Try(Box::new(celc_parser::TryCatchExpr {
                body: self.body(&t.body, depth + 1)?,
                of_matcher: match &t.of_matcher {
                    Some((s, e)) => Some((s.clone(), Box::new(self.expr(e, false, depth + 1)?))),
                    None => None,
                },
                catch_matcher: match &t.catch_matcher {
                    Some((s, ht, e)) => Some((s.clone(), *ht, Box::new(self.expr(e, false, depth + 1)?))),
                    None => None,
                },
                after_body: self.body(&t.after_body, depth + 1)?,
            }))),
            Expr::Unary{operator,operand} if operator=="await"&&self.async_mode=>{
                let Expr::Call{callee,arguments}=operand.as_ref() else{return fail("Actor await requires a named call");};
                if !matches!(callee.as_ref(),Expr::Variable(_)){return fail("Actor await requires a named call");}
                Ok(Expr::Unary{operator:operator.clone(),operand:Box::new(Expr::Call{
                    callee:callee.clone(),arguments:arguments.iter().map(|value|self.expr(value,false,depth+1)).collect::<Result<_>>()?,
                })})
            }
            Expr::Unary { operator, .. } if matches!(operator.as_str(), "await"|"&") =>
                fail("Actor VM handlers cannot suspend or create borrowed references"),
            Expr::Unary { operator, operand } => Ok(Expr::Unary {
                operator: operator.clone(), operand: Box::new(self.expr(operand, false, depth + 1)?),
            }),
            Expr::Binary { operator, left, right } => Ok(Expr::Binary {
                operator: operator.clone(),
                left: Box::new(self.expr(left, matches!(operator.as_str(), "="|"+="|"-="|"*="|"/="|"%="), depth + 1)?),
                right: Box::new(self.expr(right, false, depth + 1)?),
            }),
            Expr::Call { callee, arguments } => {
                let Expr::Variable(name) = callee.as_ref() else {
                    return fail("Actor VM indirect/helper calls require resumable call frames");
                };
                if !(pure_intrinsic(name) || celc_mir::codecs::is_builtin(name)||self.constructors.contains(name)||self.helpers.contains(name)||
                    self.async_mode&&matches!(name.as_str(),"print"|"print_i64"|"print_u64"|"print_bool"|"std::debug::stacktrace"|"std::code::apply")) {
                    return fail(format!("Actor VM helper/effect call {name} requires a resumable execution contract"));
                }
                let arguments = arguments.iter().enumerate().map(|(index, value)|
                    self.expr(value, index == 0 && mutator(name), depth + 1)).collect::<Result<Vec<_>>>()?;
                Ok(Expr::Call { callee: callee.clone(), arguments })
            }
            Expr::Record { name, fields } => Ok(Expr::Record {
                name: name.clone(), fields: fields.iter().map(|(name, value)|
                    Ok((name.clone(), self.expr(value, false, depth + 1)?))).collect::<Result<Vec<_>>>()?,
            }),
            Expr::Array(values) => Ok(Expr::Array(values.iter().map(|value|
                self.expr(value, false, depth + 1)).collect::<Result<Vec<_>>>()?)),
            Expr::Slice { base, start, end } => Ok(Expr::Slice {
                base: Box::new(self.expr(base, false, depth + 1)?),
                start: start.as_ref().map(|value| self.expr(value, false, depth + 1).map(Box::new)).transpose()?,
                end: end.as_ref().map(|value| self.expr(value, false, depth + 1).map(Box::new)).transpose()?,
            }),
            _ => Ok(expression.clone()),
        }
    }
    pub(crate) fn body(&self, statements: &[Statement], depth: usize) -> Result<Vec<Statement>> {
        let _ = depth;
        statements.iter().map(|statement| Ok(match statement {
            Statement::Let { name, ty, value } => {
                source_name(name)?;
                Statement::Let { name: name.clone(), ty: ty.clone(), value: self.expr(value, false, 0)? }
            }
            Statement::Expr(value) => Statement::Expr(self.expr(value, false, 0)?),
            Statement::Return(value) => Statement::Return(value.as_ref().map(|value| self.expr(value, false, 0)).transpose()?),
            Statement::Block(body) => Statement::Block(self.body(body, depth + 1)?),
            Statement::If { condition, then_body, else_body } => Statement::If {
                condition: self.expr(condition, false, 0)?,
                then_body: self.body(then_body, depth + 1)?,else_body: self.body(else_body, depth + 1)?,
            },
            Statement::While { condition, body } => Statement::While {
                condition: self.expr(condition, false, 0)?,body: self.body(body, depth + 1)?,
            },
            Statement::For { name, iterable, body } => {
                source_name(name)?;
                Statement::For { name: name.clone(), iterable: self.expr(iterable, false, 0)?, body: self.body(body, depth + 1)? }
            }
            Statement::Match { scrutinee, arms } => Statement::Match {
                scrutinee: self.expr(scrutinee, false, 0)?,
                arms: self.arms(arms, depth + 1)?,
            },
            Statement::Break => Statement::Break,Statement::Continue => Statement::Continue,
        })).collect()
    }
    fn arms(&self, arms: &[MatchArm], depth: usize) -> Result<Vec<MatchArm>> {
        arms.iter().map(|arm| {
            if let Pattern::Variant { binding: Some(name), .. } = &arm.pattern { source_name(name)?; }
            Ok(MatchArm { pattern: arm.pattern.clone(), body: self.body(&arm.body, depth)? })
        }).collect()
    }
}

/// Lower one selected synchronous Actor to recoverable, fuel-budgeted MIR.
/// Every successful return captures the complete state in stable field-ID
/// order; arithmetic/trap faults produce no successful captured commit.
pub fn lower_actor_vm_plan(program: &Program, actor_name: &str, version: u32)
    -> Result<(ActorTypeContract, Vec<MirFunction>)>
{
    let contract = ActorTypeContract::compile(program, actor_name, version)?;
    let actor = program.items.iter().find_map(|item| match item {
        Item::Actor(actor) if actor.name == actor_name => Some(actor), _ => None,
    }).ok_or_else(|| CodegenError("Actor VM declaration missing".into()))?;
    source_name(&actor.name)?;
    let helpers=celc_mir::helpers::reachable(program,&actor.handlers).map_err(|error|CodegenError(error.message))?;
    let mut selected_items=vec![Item::Actor(actor.clone())];
    selected_items.extend(helpers.iter().cloned().map(Item::Function));
    let selected = Program {aliases:Vec::new(),traits:Vec::new(),impls:Vec::new(), module: program.module.clone(), imports: program.imports.clone(),
        types: program.types.clone(), items:selected_items, spans: program.spans.clone() };
    let mut diagnostics = celc_hir::check_actor_vm(&selected).into_iter()
        .map(|error| format!("{}: {}", error.code, error.message)).collect::<Vec<_>>();
    diagnostics.extend(celc_effects::check_actor_vm(&selected).into_iter()
        .map(|error| format!("{}: {}", error.code, error.message)));
    if !diagnostics.is_empty() { return fail(diagnostics.join("\n")); }
    let rewrite = Rewrite::new(actor, &program.types,&helpers)?;
    let mut captures = HashMap::new();let mut functions = Vec::new();
    let mut state_parameters = Vec::new();let mut capture_names = Vec::new();
    for field in &contract.state {
        let source = actor.state.iter().find(|source| source.name == field.name)
            .ok_or_else(|| CodegenError("Actor VM state contract differs from source".into()))?;
        let name = rewrite.fields.get(&field.name).ok_or_else(|| CodegenError("Actor VM state binding missing".into()))?.clone();
        capture_names.push(name.clone());state_parameters.push(Parameter { name, ty: source.ty.clone() });
    }
    for handler in &actor.handlers {
        if handler.is_async || !handler.type_params.is_empty() {
            return fail("Actor VM handlers require concrete synchronous signatures");
        }
        let mut parameters = state_parameters.clone();
        for parameter in &handler.params { source_name(&parameter.name)?;parameters.push(parameter.clone()); }
        let name = format!("{PREFIX}{}_{}", actor.name, handler.name);
        captures.insert(name.clone(), capture_names.clone());
        functions.push(Item::Function(Function { name, params: parameters, output: handler.output.clone(),
            type_params: Vec::new(), type_bounds: Vec::new(),where_clause:vec![], is_async: false, public: false, message_id: None,
            body: rewrite.body(&handler.body, 0)? }));
    }
    functions.extend(rewrite.helpers(&helpers)?);
    let rewritten = Program {aliases:Vec::new(),traits:Vec::new(),impls:Vec::new(), module: None, imports: Vec::new(), types: program.types.clone(), items: functions, spans: program.spans.clone() };
    let mut diagnostics = celc_hir::check_dynamic(&rewritten).into_iter()
        .map(|error| format!("{}: {}", error.code, error.message)).collect::<Vec<_>>();
    diagnostics.extend(celc_ownership::check(&rewritten).into_iter()
        .map(|error| format!("{}: {}", error.code, error.message)));
    if !diagnostics.is_empty() { return fail(diagnostics.join("\n")); }
    let functions = nested::lower_vm_with_captures(&rewritten, &captures).map_err(|error| CodegenError(error.0))?;
    if functions.iter().flat_map(|function| &function.blocks).flat_map(|block| &block.operations)
        .any(|operation| matches!(operation, Op::Call { name,.. }|Op::CallUnit { name,.. } if !rewrite.helpers.contains(name)))
    {
        return fail("Actor VM helper/effect calls require resumable call frames");
    }
    Ok((contract, functions))
}
impl Rewrite{
 pub(crate) fn helpers(&self,helpers:&[Function])->Result<Vec<Item>>{
  let rewrite=Rewrite{fields:HashMap::new(),constructors:self.constructors.clone(),helpers:self.helpers.clone(),async_mode:false};
  helpers.iter().map(|helper|{
   source_name(&helper.name)?;
   for parameter in &helper.params{source_name(&parameter.name)?;}
   let mut helper=helper.clone();helper.body=rewrite.body(&helper.body,0)?;
   Ok(Item::Function(helper))
  }).collect()
 }
}
impl Rewrite{
 pub(crate) fn enable_async(&mut self){self.async_mode=true;}
 pub(crate) fn state_name(&self,name:&str)->Result<String>{
  self.fields.get(name).cloned().ok_or_else(||CodegenError("unknown async Actor state field".into()))
 }
}
