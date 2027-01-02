//! Conservative compile-time effect analysis for the M0 language subset.
//! Failing closed is deliberate: purity and suspension are safety contracts.
use celc_parser::{Actor,Expr,Function,Item,Program,Statement};
pub mod summary;
#[derive(Debug,Clone,PartialEq,Eq)]
pub struct Diagnostic{pub code:&'static str,pub message:String}
fn diag(code:&'static str,message:impl Into<String>)->Diagnostic{
 Diagnostic{code,message:message.into()}
}
#[derive(Copy,Clone)]
enum Context{Sync,Async,ActorSync,ActorAsync,ActorVmSync,OwnedAsyncVm,Upgrade}
impl Context{
 fn allows_await(self)->bool{matches!(self,Context::Async|Context::ActorAsync|Context::OwnedAsyncVm)}
 fn is_upgrade(self)->bool{matches!(self,Context::Upgrade)}
 fn allows_collections(self)->bool{matches!(self,Context::Sync|Context::ActorVmSync|Context::OwnedAsyncVm)}
}
const MAX_EFFECT_DIAGNOSTICS:usize=128;
fn inspect_expr(expr:&Expr,context:Context,diags:&mut Vec<Diagnostic>){
 if diags.len()>=MAX_EFFECT_DIAGNOSTICS{return;}
 match expr{
  Expr::Case{scrutinee,arms}=>{
   inspect_expr(scrutinee,context,diags);
   for arm in arms{inspect_body(&arm.body,context,diags);}
  }
  Expr::Try(t)=>{
   inspect_body(&t.body,context,diags);
   if let Some((_,e))=&t.of_matcher{inspect_expr(e,context,diags);}
   if let Some((_,_,e))=&t.catch_matcher{inspect_expr(e,context,diags);}
   inspect_body(&t.after_body,context,diags);
  }
  Expr::Typed{expression,..}=>inspect_expr(expression,context,diags),
  Expr::MapLiteral(..)|Expr::BinaryLiteral(..)|Expr::Comprehension{..}=>{
   if !context.allows_collections(){
    diags.push(diag("CollectionUnsupportedProfile","Map/Binary/comprehensions require ordinary synchronous functions"));
   }
   for child in celc_parser::comprehension::children(expr){inspect_expr(child,context,diags);}
  }
  Expr::Unary{operator,operand}=>{
   if operator=="await"&&!context.allows_await(){
    diags.push(diag("AwaitOutsideAsync","await requires an async function or handler"));
   }
   if context.is_upgrade()&&operator=="await"{
    diags.push(diag("UpgradeHasExternalEffect","upgrade migration may not await"));
   }
   inspect_expr(operand,context,diags);
  }
  Expr::Binary{operator,left,right}=>{
   if context.is_upgrade()&&matches!(operator.as_str(),"="|"+="|"-="|"*="|"/="|"%="){
    diags.push(diag("UpgradeHasExternalEffect",
     "migration expressions cannot mutate borrowed state"));
   }
   inspect_expr(left,context,diags);
   inspect_expr(right,context,diags);
  }
  Expr::Call{callee,arguments}=>{
   // Until effect signatures/call graph are frozen, all calls in the
   // canonical migration language are conservatively rejected.
   if context.is_upgrade()&&!matches!(callee.as_ref(),Expr::Variable(name) if matches!(name.as_str(),"Ok"|"Err"|"Some"|"None")){
    diags.push(diag("UpgradeHasExternalEffect",
     "migration calls are denied until pure-effect signatures are verified"));
   }
   inspect_expr(callee,context,diags);
   for argument in arguments{inspect_expr(argument,context,diags);}
  }
  Expr::Field{base,..}|Expr::Group(base)=>inspect_expr(base,context,diags),
  Expr::Record{fields,..}=>{
   for (_,value) in fields{inspect_expr(value,context,diags);}
  }
  Expr::Array(values)=>{
   for value in values{inspect_expr(value,context,diags);}
  }
  Expr::Index{base,index}=>{
   inspect_expr(base,context,diags);inspect_expr(index,context,diags);
  }
  Expr::Slice{base,start,end}=>{
   inspect_expr(base,context,diags);
   for bound in start.iter().chain(end){inspect_expr(bound,context,diags);}
  }
  Expr::Integer(_)|Expr::UnsignedInteger(_)|Expr::WideInteger(_)|Expr::Char(_)|Expr::Float(_)|Expr::Boolean(_)|Expr::String(_)|Expr::Atom(_)|Expr::Variable(_)=>{}
 }
}
fn inspect_stmt(stmt:&Statement,context:Context,diags:&mut Vec<Diagnostic>){
 if diags.len()>=MAX_EFFECT_DIAGNOSTICS{return;}
 match stmt{
  Statement::Let{value,..}|Statement::Expr(value)=>inspect_expr(value,context,diags),
  Statement::Return(Some(value))=>inspect_expr(value,context,diags),
  Statement::Return(None)=>{},
  Statement::Block(body)=>inspect_body(body,context,diags),
  Statement::If{condition,then_body,else_body}=>{
   inspect_expr(condition,context,diags);
   inspect_body(then_body,context,diags);
   inspect_body(else_body,context,diags);
  }
  Statement::While{condition,body}=>{
   if context.is_upgrade(){
    diags.push(diag("UpgradeUnboundedWork","unbounded while loop is prohibited inside upgrade"));
   }
   inspect_expr(condition,context,diags);inspect_body(body,context,diags);
  }
  Statement::For{iterable,body,..}=>{
   if !context.allows_collections(){
    diags.push(diag("ForUnsupportedProfile",
     "for traversal is supported only in ordinary synchronous functions"));
   }
   inspect_expr(iterable,context,diags);inspect_body(body,context,diags);
  }
  Statement::Break|Statement::Continue=>{},
  Statement::Match{scrutinee,arms}=>{
   inspect_expr(scrutinee,context,diags);
   // Every arm is traversed: an unreachable/effectful arm cannot
   // smuggle an external call into an upgrade migration.
   for arm in arms{inspect_body(&arm.body,context,diags);}
  }
 }
}
fn inspect_body(body:&[Statement],context:Context,diags:&mut Vec<Diagnostic>){
 for stmt in body{
  if diags.len()>=MAX_EFFECT_DIAGNOSTICS{break;}
  inspect_stmt(stmt,context,diags);
 }
}
fn inspect_fn(function:&Function,diags:&mut Vec<Diagnostic>,owned_async_vm:bool){
 let context=if function.is_async{
  if owned_async_vm{Context::OwnedAsyncVm}else{Context::Async}
 }else{Context::Sync};
 inspect_body(&function.body,context,diags);
}
fn inspect_actor(actor:&Actor,diags:&mut Vec<Diagnostic>,actor_vm:bool,owned_async_vm:bool,summaries:Option<&std::collections::HashMap<String,summary::Effects>>,constructors:&std::collections::HashSet<String>){
 // Construction is synchronous; initializer expressions must not hide
 // an explicit suspension in nested aggregates or comprehensions.
 for field in &actor.state{
  if diags.len()>=MAX_EFFECT_DIAGNOSTICS{break;}
  let before=diags.len();
  inspect_expr(&field.initial,Context::Sync,diags);
  if !diags[before..].iter().any(|d|d.code=="AwaitOutsideAsync"){
   if let Some(summaries)=summaries{
    let effects=summary::expression_effects(&field.initial,&actor.params,summaries,constructors);
    if effects.contains(summary::Effects::SUSPEND){
     diags.push(diag("InitializerMaySuspend","Actor state initializer calls a potentially suspending function"));
    }else if effects.contains(summary::Effects::UNKNOWN){
     diags.push(diag("InitializerUnknownEffect","Actor state initializer calls an unresolved or indirectly dispatched function"));
    }else if effects.contains(summary::Effects::IO){
     diags.push(diag("InitializerRuntimeEffect","Actor state initializer cannot perform runtime I/O or submit Actor operations"));
    }
   }
  }
 }
 for handler in &actor.handlers{
  let context=if handler.is_async{if owned_async_vm{Context::OwnedAsyncVm}else{Context::ActorAsync}}else if actor_vm||owned_async_vm{Context::ActorVmSync}else{Context::ActorSync};
  inspect_body(&handler.body,context,diags);
 }
 for upgrade in &actor.upgrades{inspect_body(&upgrade.body,Context::Upgrade,diags);}
}
pub fn check(program:&Program)->Vec<Diagnostic>{
 check_profile(program,false,false)
}
pub fn check_actor_vm(program:&Program)->Vec<Diagnostic>{check_profile(program,true,false)}
pub fn check_owned_async_vm(program:&Program)->Vec<Diagnostic>{check_profile(program,false,true)}
fn check_profile(program:&Program,actor_vm:bool,owned_async_vm:bool)->Vec<Diagnostic>{
 if let Err(error)=celc_parser::ast_budget::validate_program(program){
  return vec![diag("EffectAnalysisBudget",error.message)];
 }
 let mut diagnostics=Vec::new();
 let constructors=summary::constructors(program);
 let summaries=program.items.iter().any(|item|matches!(item,Item::Actor(actor) if !actor.state.is_empty())).then(||summary::summarize_checked(program,&constructors));
 for item in &program.items{
  if diagnostics.len()>=MAX_EFFECT_DIAGNOSTICS{break;}
  match item{
   Item::Function(function)=>inspect_fn(function,&mut diagnostics,owned_async_vm),
   Item::Actor(actor)=>inspect_actor(actor,&mut diagnostics,actor_vm,owned_async_vm,summaries.as_ref(),&constructors),
  }
 }
 // Trait defaults and inherent/trait implementations are executable
 // bodies too. Do not rely on specialization to visit every declaration.
 for declaration in &program.traits{
  for method in &declaration.methods{
   if method.has_default{inspect_fn(&method.function,&mut diagnostics,owned_async_vm);}
  }
 }
 for declaration in &program.impls{
  for method in &declaration.methods{inspect_fn(method,&mut diagnostics,owned_async_vm);}
 }
 // A consumer may filter profile-specific errors. An exhausted scan
 // must retain a fail-closed diagnostic even when those errors disappear.
 if diagnostics.len()>=MAX_EFFECT_DIAGNOSTICS{
  diagnostics.truncate(MAX_EFFECT_DIAGNOSTICS-1);
  diagnostics.push(diag("EffectAnalysisBudget","effect diagnostics exhausted; analysis is incomplete"));
 }
 diagnostics
}
#[cfg(test)]
mod tests{
 use super::*;
 use celc_parser::parse;
 #[test]
 fn initializer_and_trait_default_cannot_hide_explicit_await(){
  let source="actor A { state { n: i64 = await get() } Ping(): i64 -> state.n. }";
  assert!(check(&parse(source).unwrap()).iter().any(|d|d.code=="AwaitOutsideAsync"));
  let source="trait T { read(value: Self): i64 -> return await get() . }";
  assert!(check(&parse(source).unwrap()).iter().any(|d|d.code=="AwaitOutsideAsync"));
 }
 #[test]
 fn effect_diagnostics_are_bounded(){
  let source=format!("f() -> {}.",(0..200).map(|_|"await get()").collect::<Vec<_>>().join(", "));
  let diagnostics=check(&parse(&source).unwrap());
  assert_eq!(diagnostics.len(),MAX_EFFECT_DIAGNOSTICS);
 }
 #[test]
 fn record_fields_cannot_hide_suspension_or_upgrade_effects(){
  let source="sync() -> value=Wrap{first:0,second:Inner{value:await fetch()}}.";
  assert!(check(&parse(source).unwrap()).iter().any(|d|d.code=="AwaitOutsideAsync"));
  let source="actor A version 2{code_change(1, old) -> Wrap{first:touch(),second:other()}.}";
  let diagnostics=check(&parse(source).unwrap());
  assert_eq!(diagnostics.iter().filter(|d|d.code=="UpgradeHasExternalEffect").count(),2,
   "every initializer field must be checked: {diagnostics:?}");
 }
 #[test]
 fn array_elements_indices_and_slice_bounds_are_all_checked(){
  let source="sync() -> value=[await one(),await two()][await index()][await start()..await stop()].";
  let diagnostics=check(&parse(source).unwrap());
  assert_eq!(diagnostics.iter().filter(|d|d.code=="AwaitOutsideAsync").count(),5,
   "every array/index/slice child must be checked: {diagnostics:?}");
  let source="actor A version 2{code_change(1, old) -> [one(),two()][index()][start()..stop()].}";
  let diagnostics=check(&parse(source).unwrap());
  assert_eq!(diagnostics.iter().filter(|d|d.code=="UpgradeHasExternalEffect").count(),5,
   "every nested call must be checked: {diagnostics:?}");
 }
 #[test]
 fn match_arms_cannot_hide_effects_inside_upgrade(){
  let ast=celc_parser::parse(
   "actor X version 2 { code_change(1, old) -> case true of true -> print(old); false -> old end. }"
  ).unwrap();
  assert!(check(&ast).iter().any(|d|d.code=="UpgradeHasExternalEffect"));
 }
 #[test]
 fn await_inside_match_requires_async_handler(){
  let ast=celc_parser::parse(
   "sync(flag:bool) -> case flag of true -> begin await fetch() end; false -> begin return end end ."
  ).unwrap();
  assert!(check(&ast).iter().any(|d|d.code=="AwaitOutsideAsync"));
 }
 #[test]
 fn rejects_effectful_upgrade(){
  let source="actor X version 2 { code_change(1, old) -> print(old). }";
  let ast=parse(source).unwrap();
  assert!(check(&ast).iter().any(|e|e.code=="UpgradeHasExternalEffect"));
 }
 #[test]
 fn rejects_await_in_sync(){
  let ast=parse("main(): i64 -> return await foo() .").unwrap();
  assert!(check(&ast).iter().any(|e|e.code=="AwaitOutsideAsync"));
 }
 #[test]
 fn initializer_detects_parenthesized_and_stdlib_suspending_calls(){
  let paren="async slow(): i64 -> return 1 . actor A { state { n: i64 = (slow)() } Ping(): i64 -> state.n. }";
  assert!(check(&parse(paren).unwrap()).iter().any(|d|d.code=="InitializerMaySuspend"));
  let stdlib="actor A { state { n: i64 = std::fs::size(\"x\") } Ping(): i64 -> state.n. }";
  assert!(check(&parse(stdlib).unwrap()).iter().any(|d|d.code=="InitializerMaySuspend"));
 }
 #[test]
 fn initializer_uses_shared_runtime_registry_and_denies_unknown_effects(){
  for expression in ["std::table::get(1, <<1>>)", "std::atomic::load_i64(1)", "try_request(worker, Worker::Get())", "(std::fs::size)(\"x\")"]{
   let source=format!("actor A {{ state {{ n: i64 = {expression} }} Ping(): i64 -> state.n. }}");
   assert!(check(&parse(&source).unwrap()).iter().any(|d|d.code=="InitializerMaySuspend"),"{source}");
  }
  let source="actor A { state { n: i64 = unknown() } Ping(): i64 -> state.n. }";
  assert!(check(&parse(source).unwrap()).iter().any(|d|d.code=="InitializerUnknownEffect"));
  let source="enum Status { Idle, Ready(i64) } actor A { state { n: Status = Status::Ready(1) } Ping(): Status -> state.n. }";
  assert!(!check(&parse(source).unwrap()).iter().any(|d|d.code.starts_with("Initializer")));
 }
 #[test]
 fn ambiguous_function_summaries_union_all_definitions(){
  let mut ast=parse("async dup(): i64 -> return 1 . other(): i64 -> return 2 . actor A { state { n: i64 = dup() } Ping(): i64 -> state.n. }").unwrap();
  if let Item::Function(f)=&mut ast.items[1]{f.name="dup".into();}
  let summaries=summary::summarize(&ast).unwrap();
  assert!(summaries["dup"].contains(summary::Effects::SUSPEND));
  assert!(check(&ast).iter().any(|d|d.code=="InitializerMaySuspend"));
 }
}
