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
  let is_pure_after_try=matches!(statement,Statement::Expr(Expr::Try(t)) if t.of_matcher.is_none()&&t.catch_matcher.is_none());
  let statement=if is_last&&reply.is_some()&&!is_pure_after_try{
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
   Statement::Expr(Expr::Try(mut t)) if t.of_matcher.is_none()&&t.catch_matcher.is_none()=>{
    t.body=returns(&t.body,name,fields,reply,is_last)?;
    output.push(Statement::Expr(Expr::Try(t)));
   }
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
 check_program_effects(program)?;
 let (contract,sources)=lower_sources(program,actor_name,version)?;
 let plans=sources.into_iter().map(|(id,(source,name))|
  owned::lower(&source,&name).map(|plan|(id,plan)).map_err(|error|CodegenError(error.0))).collect::<Result<_>>()?;
 Ok((contract,plans))
}
pub fn check_program_effects(program:&Program)->Result<()>{
 let effects=celc_effects::check_owned_async_vm(program).into_iter()
  .filter(|error|matches!(error.code,"AwaitOutsideAsync"|"EffectAnalysisBudget"|"InitializerMaySuspend"|"InitializerUnknownEffect"|"InitializerRuntimeEffect"))
  .map(|error|error.message).collect::<Vec<_>>();
 if !effects.is_empty(){return Err(CodegenError(effects.join("\n")));}
 Ok(())
}
pub fn lower_programs(program:&Program,actor_name:&str,version:u32,external:&[&str])->Result<(ActorTypeContract,BTreeMap<u32,OwnedProgram>)>{
 check_program_effects(program)?;
 lower_programs_checked(program,actor_name,version,external)
}
pub fn lower_programs_checked(program:&Program,actor_name:&str,version:u32,external:&[&str])->Result<(ActorTypeContract,BTreeMap<u32,OwnedProgram>)>{
 lower_with(program,actor_name,version,|source,name|owned::lower_program_external(source,name,external))
}
pub fn lower_managed_programs(program:&Program,actor_name:&str,version:u32)->Result<(ActorTypeContract,BTreeMap<u32,OwnedProgram>)>{
 check_program_effects(program)?;
 lower_managed_programs_checked(program,actor_name,version)
}
pub fn lower_managed_programs_checked(program:&Program,actor_name:&str,version:u32)->Result<(ActorTypeContract,BTreeMap<u32,OwnedProgram>)>{
 lower_with(program,actor_name,version,owned::lower_managed_program)
}
fn lower_with(program:&Program,actor_name:&str,version:u32,lower:impl Fn(&Program,&str)->std::result::Result<OwnedProgram,celc_async_mir::Error>)->Result<(ActorTypeContract,BTreeMap<u32,OwnedProgram>)>{
 let (contract,sources)=lower_sources(program,actor_name,version)?;
 let plans=sources.into_iter().map(|(id,(source,name))|
  lower(&source,&name).map(|plan|(id,plan)).map_err(|error|CodegenError(error.0))).collect::<Result<_>>()?;
 Ok((contract,plans))
}
fn collect_expr_refs(expr:&Expr,out:&mut std::collections::BTreeSet<String>){
 match expr{
  Expr::Integer(_)|Expr::UnsignedInteger(_)|Expr::WideInteger(_)|Expr::Float(_)|Expr::Boolean(_)|Expr::String(_)|Expr::Atom(_)|Expr::Char(_)=>{}
  Expr::Variable(name)=>{out.insert(name.clone());}
  Expr::Case{scrutinee,arms}=>{collect_expr_refs(scrutinee,out);for arm in arms{for st in &arm.body{collect_stmt_refs(st,out);}}}
  Expr::Try(t)=>{
   for st in &t.body{collect_stmt_refs(st,out);}
   if let Some((_,e))=&t.of_matcher{collect_expr_refs(e,out);}
   if let Some((_,_,e))=&t.catch_matcher{collect_expr_refs(e,out);}
   for st in &t.after_body{collect_stmt_refs(st,out);}
  }
  Expr::Typed{expression,..}|Expr::Unary{operand:expression,..}|Expr::Field{base:expression,..}|Expr::Group(expression)=>{collect_expr_refs(expression,out);}
  Expr::Binary{left,right,..}|Expr::Index{base:left,index:right}=>{collect_expr_refs(left,out);collect_expr_refs(right,out);}
  Expr::Call{callee,arguments}=>{collect_expr_refs(callee,out);for a in arguments{collect_expr_refs(a,out);}}
  Expr::Record{fields,..}=>{for (_,e) in fields{collect_expr_refs(e,out);}}
  Expr::Array(items)|Expr::BinaryLiteral(items)=>{for e in items{collect_expr_refs(e,out);}}
  Expr::MapLiteral(entries)=>{for (k,v) in entries{collect_expr_refs(k,out);collect_expr_refs(v,out);}}
  Expr::Comprehension{output,qualifiers}=>{
   match output{
    celc_parser::ComprehensionOutput::List(e)=>{collect_expr_refs(e,out);}
    celc_parser::ComprehensionOutput::Map{key,value}=>{collect_expr_refs(key,out);collect_expr_refs(value,out);}
    celc_parser::ComprehensionOutput::Binary(items)=>{for e in items{collect_expr_refs(e,out);}}
   }
   for q in qualifiers{
    match q{
     celc_parser::Qualifier::Generate{iterable,..}|celc_parser::Qualifier::MapGenerate{iterable,..}|celc_parser::Qualifier::BinaryGenerate{iterable,..}|celc_parser::Qualifier::Filter(iterable)=>{collect_expr_refs(iterable,out);}
    }
   }
  }
  Expr::Slice{base,start,end}=>{
   collect_expr_refs(base,out);
   if let Some(s)=start{collect_expr_refs(s,out);}
   if let Some(e)=end{collect_expr_refs(e,out);}
  }
 }
}
fn collect_stmt_refs(stmt:&Statement,out:&mut std::collections::BTreeSet<String>){
 match stmt{
  Statement::Let{value,..}|Statement::Expr(value)=>{collect_expr_refs(value,out);}
  Statement::Return(v)=>{if let Some(e)=v{collect_expr_refs(e,out);}}
  Statement::Block(stmts)=>{for s in stmts{collect_stmt_refs(s,out);}}
  Statement::If{condition,then_body,else_body}=>{collect_expr_refs(condition,out);for s in then_body{collect_stmt_refs(s,out);}for s in else_body{collect_stmt_refs(s,out);}}
  Statement::While{condition,body}|Statement::For{iterable:condition,body,..}=>{collect_expr_refs(condition,out);for s in body{collect_stmt_refs(s,out);}}
  Statement::Match{scrutinee,arms}=>{collect_expr_refs(scrutinee,out);for arm in arms{for s in &arm.body{collect_stmt_refs(s,out);}}}
  Statement::Break|Statement::Continue=>{}
 }
}
fn reachable_top_level_functions(program:&Program,root_body:&[Statement])->Vec<Item>{
 let mut all_fns=BTreeMap::new();
 for item in &program.items{
  if let Item::Function(f)=item{all_fns.insert(f.name.as_str(),f);}
 }
 if all_fns.is_empty(){return Vec::new();}
 let mut pending=std::collections::BTreeSet::new();
 for s in root_body{collect_stmt_refs(s,&mut pending);}
 let mut keep=std::collections::BTreeSet::new();
 while let Some(name)=pending.pop_first(){
  if let Some(func)=all_fns.get(name.as_str()){
   if keep.insert(name){
    for s in &func.body{collect_stmt_refs(s,&mut pending);}
   }
  }
 }
 program.items.iter().filter_map(|item|match item{
  Item::Function(f) if keep.contains(&f.name)=>Some(Item::Function(f.clone())),
  _=>None,
 }).collect()
}
type HandlerSources=BTreeMap<u32,(Program,String)>;
fn lower_sources(program:&Program,actor_name:&str,version:u32)->Result<(ActorTypeContract,HandlerSources)>{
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
  let mut items=reachable_top_level_functions(program,&function.body);
  let mut spans=std::collections::HashMap::with_capacity(items.len()+1);
  for item in &items{
   if let Item::Function(f)=item{
    if let Some(fs)=program.spans.get(&f.name){
     spans.insert(f.name.clone(),fs.clone());
    }
   }
  }
  items.push(Item::Function(function));
  if let Some(handler_spans)=program.spans.get(&celc_parser::actor_handler_span_key(&actor.name,&handler.name)){
   // Rewriting a handler synthesizes state loads and returns. Its original statement
   // indices no longer align, but calls still carry their own source locations.
   spans.insert(name.clone(),celc_parser::FunctionSpans{
    file:handler_spans.file.clone(),calls:handler_spans.calls.clone(),..Default::default()
   });
  }
  let source=Program{aliases:program.aliases.clone(),traits:program.traits.clone(),impls:program.impls.clone(),module:program.module.clone(),imports:program.imports.clone(),types,items,spans};
  plans.insert(id,(source,name));
 }
 Ok((contract,plans))
}
