//! Async Actor lowering with a private candidate-state result. Await only
//! yields an effect intent; the driver commits state after final completion.
use std::collections::BTreeMap;
use celc_parser::{Program,Item,Function,Type,TypeDecl,StructDecl,Parameter,Statement,Expr,MatchArm};
use celc_async_mir::owned::{self,OwnedPlan,OwnedProgram};
use super::{CodegenError,nested_contract::ActorTypeContract,owned_actor::Rewrite};
type Result<T>=std::result::Result<T,CodegenError>;
fn fail<T>(message:&str)->Result<T>{Err(CodegenError(message.into()))}
fn clone_value(name:&str)->Expr{Expr::Call{callee:Box::new(Expr::Variable("clone".into())),arguments:vec![Expr::Variable(name.into())]}}
fn result_value(name:&str,fields:&[Parameter],reply:Option<Expr>)->Expr{
 let mut values=Vec::new();
 if let Some(reply)=reply{values.push(("reply".into(),reply));}
 values.extend(fields.iter().map(|field|(field.name.clone(),clone_value(&field.name))));
 if values.is_empty(){values.push(("unit".into(),Expr::Boolean(false)));}
 Expr::Record{name:name.into(),fields:values}
}
fn returns(body:&[Statement],name:&str,fields:&[Parameter],reply:&Option<Type>,tail:bool)->Result<Vec<Statement>>{
 let mut output=Vec::new();
 for (index,statement) in body.iter().enumerate(){
  let is_last=tail&&index+1==body.len();
  let statement=if is_last&&reply.is_some(){
   if let Statement::Expr(value)=statement{Statement::Return(Some(value.clone()))}else{statement.clone()}
  }else{statement.clone()};
  match statement{
   Statement::Return(value)=>{
    let value=if let Some(value)=value{
     if celc_async_mir::control::has_await(&value){
      let ty=reply.clone().ok_or_else(||CodegenError("void Actor handler cannot return an await value".into()))?;
      let local="__cel_actor_await_reply";
      output.push(Statement::Let{name:local.into(),ty:Some(ty),value});
      Some(Expr::Variable(local.into()))
     }else{Some(value)}
    }else{None};
    if value.is_some()!=reply.is_some(){return fail("async Actor return does not match its reply signature");}
    output.push(Statement::Return(Some(result_value(name,fields,value))));
   }
   Statement::Block(inner)=>output.push(Statement::Block(returns(&inner,name,fields,reply,is_last)?)),
   Statement::If{condition,then_body,else_body}=>{
    let branch_tail=is_last&&!else_body.is_empty();
    output.push(Statement::If{condition,
     then_body:returns(&then_body,name,fields,reply,branch_tail)?,else_body:returns(&else_body,name,fields,reply,branch_tail)?});
   }
   Statement::While{condition,body}=>output.push(Statement::While{condition,body:returns(&body,name,fields,reply,false)?}),
   Statement::For{name:binding,iterable,body}=>output.push(Statement::For{name:binding,iterable,body:returns(&body,name,fields,reply,false)?}),
   Statement::Match{scrutinee,arms}=>output.push(Statement::Match{scrutinee,arms:arms.into_iter().map(|arm|
    Ok(MatchArm{pattern:arm.pattern,body:returns(&arm.body,name,fields,reply,is_last)?})).collect::<Result<_>>()?}),
   other=>output.push(other),
  }
 }
 Ok(output)
}
/// Compiler symbol for the function that executes an Actor handler.
pub fn handler_function_name(actor: &str, handler: &str) -> String {
    format!("__cel_actor_async_{actor}_{handler}")
}
/// All selected Handlers use the async segment protocol, including synchronous
/// Handlers which complete without an await. Constructors/upgrades remain
/// outside this first profile, as in ActorTypeContract.
pub fn lower(program:&Program,actor_name:&str,version:u32)->Result<(ActorTypeContract,BTreeMap<u32,OwnedPlan>)>{
 let (contract,sources)=lower_sources(program,actor_name,version)?;
 let plans=sources.into_iter().map(|(id,(source,name))|
  owned::lower(&source,&name).map(|plan|(id,plan)).map_err(|error|CodegenError(error.0))).collect::<Result<_>>()?;
 Ok((contract,plans))
}
pub fn lower_programs(program:&Program,actor_name:&str,version:u32,external:&[&str])->Result<(ActorTypeContract,BTreeMap<u32,OwnedProgram>)>{
 lower_with(program,actor_name,version,|source,name|owned::lower_program_external(source,name,external))
}
pub fn lower_managed_programs(program:&Program,actor_name:&str,version:u32)->Result<(ActorTypeContract,BTreeMap<u32,OwnedProgram>)>{
 lower_with(program,actor_name,version,owned::lower_managed_program)
}
fn lower_with(program:&Program,actor_name:&str,version:u32,lower:impl Fn(&Program,&str)->std::result::Result<OwnedProgram,celc_async_mir::Error>)->Result<(ActorTypeContract,BTreeMap<u32,OwnedProgram>)>{
 let (contract,sources)=lower_sources(program,actor_name,version)?;
 let plans=sources.into_iter().map(|(id,(source,name))|
  lower(&source,&name).map(|plan|(id,plan)).map_err(|error|CodegenError(error.0))).collect::<Result<_>>()?;
 Ok((contract,plans))
}
type HandlerSources=BTreeMap<u32,(Program,String)>;
fn lower_sources(program:&Program,actor_name:&str,version:u32)->Result<(ActorTypeContract,HandlerSources)>{
 let effects=celc_effects::check(program).into_iter()
  .filter(|error|matches!(error.code,"AwaitOutsideAsync"|"EffectAnalysisBudget"|"InitializerMaySuspend"|"InitializerUnknownEffect"|"InitializerRuntimeEffect"))
  .map(|error|error.message).collect::<Vec<_>>();
 if !effects.is_empty(){return Err(CodegenError(effects.join("\n")));}
 let contract=ActorTypeContract::compile_async_vm(program,actor_name,version)?;
 let actor=program.items.iter().find_map(|item|match item{Item::Actor(actor) if actor.name==actor_name=>Some(actor),_=>None})
  .ok_or_else(||CodegenError("async Actor missing".into()))?;
 if actor.name=="state"||actor.name.starts_with("__cel_actor_"){return fail("reserved async Actor name");}
 let helpers=celc_mir::helpers::reachable(program,&actor.handlers).map_err(|error|CodegenError(error.message))?;
 let mut rewrite=Rewrite::new(actor,&program.types,&helpers)?;rewrite.enable_async();
 let state=contract.state.iter().map(|field|{
  let source=actor.state.iter().find(|source|source.name==field.name).ok_or_else(||CodegenError("async state identity mismatch".into()))?;
  Ok(Parameter{name:rewrite.state_name(&field.name)?,ty:source.ty.clone()})
 }).collect::<Result<Vec<_>>>()?;
 let mut plans=BTreeMap::new();
 for handler in &actor.handlers{
  if !handler.type_params.is_empty(){return fail("async Actor Handlers must be concrete");}
  let id=handler.message_id.ok_or_else(||CodegenError("async Handler requires stable ID".into()))?;
  let name=handler_function_name(&actor.name,&handler.name);
  let result_name=format!("{name}_result");
  let mut fields=Vec::new();if let Some(reply)=&handler.output{fields.push(Parameter{name:"reply".into(),ty:reply.clone()});}
  fields.extend(state.clone());if fields.is_empty(){fields.push(Parameter{name:"unit".into(),ty:Type{name:"bool".into(),arguments:Vec::new()}});}
  let mut types=program.types.clone();types.push(TypeDecl::Struct(StructDecl{type_params:Vec::new(),type_bounds:Vec::new(),where_clause:vec![],name:result_name.clone(),fields,public:false}));
  let body=rewrite.body(&handler.body,0)?;
  let body=if celc_async_mir::control::has_propagation(&body){
  let mut original=Function{name:name.clone(),params:state.iter().cloned().chain(handler.params.iter().cloned()).collect(),output:handler.output.clone(),
   type_params:vec![],type_bounds:vec![],where_clause:vec![],is_async:true,public:false,message_id:None,body};
  let original_program=Program{aliases:program.aliases.clone(),traits:program.traits.clone(),impls:program.impls.clone(),module:program.module.clone(),imports:program.imports.clone(),types:program.types.clone(),items:program.items.iter().filter_map(|i|match i{Item::Function(f)=>Some(Item::Function(f.clone())),_=>None}).chain(std::iter::once(Item::Function(original.clone()))).collect(),spans:program.spans.clone()};
  let typed=celc_async_mir::builtins::inject(&original_program).map_err(|e|CodegenError(e.0))?;
  let mut errors=celc_ownership::check(&typed).into_iter().map(|e|e.message).collect::<Vec<_>>();
  errors.extend(celc_effects::check_owned_async_vm(&typed).into_iter().map(|e|e.message));
  if !errors.is_empty(){return Err(CodegenError(errors.join("; ")));}
  original=celc_hir::infer_async_body(&typed,&name).map_err(|errors|CodegenError(errors.into_iter().map(|e|e.message).collect::<Vec<_>>().join("; ")))?;
  let original=celc_async_mir::control::expand_propagation(&typed,&original).map_err(|e|CodegenError(e.0))?;
  original.body
  }else{body};
  let mut body=returns(&body,&result_name,&state,&handler.output,true)?;
  if handler.output.is_none()&&!matches!(body.last(),Some(Statement::Return(_))){
   body.push(Statement::Return(Some(result_value(&result_name,&state,None))));
  }
  let mut params=state.clone();params.extend(handler.params.clone());
  let function=Function{name:name.clone(),params,output:Some(Type{name:result_name,arguments:Vec::new()}),
   type_params:Vec::new(),type_bounds:Vec::new(),where_clause:vec![],is_async:true,public:false,message_id:None,body};
  let mut items=program.items.iter().filter_map(|item|match item{Item::Function(function)=>Some(Item::Function(function.clone())),_=>None}).collect::<Vec<_>>();
  items.push(Item::Function(function));
  let mut spans=program.spans.clone();
  if let Some(handler_spans)=spans.remove(&celc_parser::actor_handler_span_key(&actor.name,&handler.name)){
   // Rewriting a handler synthesizes state loads and returns. Its original statement
   // indices no longer align, but calls still carry their own source locations.
   spans.insert(name.clone(),celc_parser::FunctionSpans{
    file:handler_spans.file,calls:handler_spans.calls,..Default::default()
   });
  }
  let source=Program{aliases:program.aliases.clone(),traits:program.traits.clone(),impls:program.impls.clone(),module:program.module.clone(),imports:program.imports.clone(),types,items,spans};
  plans.insert(id,(source,name));
 }
 Ok((contract,plans))
}
