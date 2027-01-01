//! One-shot dynamic entry lifecycle. Async main is a private, stateless Actor
//! Handler so scheduling, standard I/O and cleanup share the existing owner.
//! Prepared plans are validated before starting threads or submitting effects.
use std::sync::{Arc,atomic::Ordering,mpsc::RecvTimeoutError};
use std::collections::HashSet;
use std::time::{Duration,Instant};
use cel_code_lifetime::CodeImage;
use cel_runtime::Vm;
use cel_nested_vm::{async_actor::Plan,scheduled_actor::{Service,Config},owned_async};
use celc_async_mir::{builtins,owned::SegmentExit};
use celc_mir::{sum_layout::{Value,ValueShape},value_wire};
use celc_parser::{Program,Item,Actor,Function,Statement};
use crate::{Diagnostic,Execution,Mode,Options,Outcome,Runtime,Result};

const ENTRY_ACTOR:&str="__cel_dynamic_entry";
fn error(stage:&'static str,code:&str,message:impl Into<String>)->Vec<Diagnostic>{vec![Diagnostic::new(stage,code,message)]}
pub(super) fn empty_outcome()->Outcome{Outcome{reply:None,output:Vec::new(),stats:Default::default(),error:None}}
#[derive(Clone)]
pub(crate) struct Prepared{pub(crate) plan:Arc<Plan>,pub(crate) handler:u32,pub(crate) arguments:Vec<Value>,pub(crate) result:Option<ValueShape>,pub(crate) catalog:Option<Arc<cel_nested_vm::local_actor::Catalog>>,pub(crate) image:Arc<CodeImage>,pub(crate) service:Option<cel_nested_vm::scheduled_actor::ServicePolicy>}
fn prepare(ast:Program,mode:Mode,entry:&str,runtime:&Runtime)->Result<Prepared>{
 if runtime.schema_version==0{return Err(error("arguments","E_SCHEMA_VERSION","Schema version must be positive"));}
 prepare_image(ast,mode,entry,runtime,Arc::new(CodeImage::new(1,[0;32],runtime.schema_version,())))
}
pub(crate) fn prepare_image(ast:Program,mode:Mode,entry:&str,runtime:&Runtime,image:Arc<CodeImage>)->Result<Prepared>{
 prepare_image_inner(ast,mode,entry,runtime,image,false).map(|(prepared,_)|prepared)
}
pub(super) fn check_linked_project(ast:Program)->Result<()>{
 let runtime=Runtime{check_only:true,..Runtime::default()};
 let image=Arc::new(CodeImage::new(1,[0;32],runtime.schema_version,()));
 if let Some(res)=try_prepare_proc(&ast,Mode::Program,"main",&runtime,Arc::clone(&image))?{
  let _=res;
  return Ok(());
 }
 prepare_image_inner(ast,Mode::Program,"main",&runtime,image,true).map(|_|())
}
/// Return the checked, specialized call graph, including inferred suspension and lowered callable dispatch.
pub(crate) fn check_library(ast:Program,entry:&str,runtime:&Runtime)->Result<Program>{
 let image=Arc::new(CodeImage::new(1,[0;32],1,()));
 if let Some((_,program))=try_prepare_proc(&ast,Mode::Program,entry,runtime,Arc::clone(&image))?{
  return Ok(program);
 }
 prepare_image_inner(ast,Mode::Program,entry,runtime,image,true).map(|(_,program)|program)
}
fn prepare_image_inner(mut ast:Program,mode:Mode,entry:&str,runtime:&Runtime,image:Arc<CodeImage>,build:bool)->Result<(Prepared,Program)>{
 if !ast.imports.is_empty(){return Err(error("link","E_IMPORTS","link async imports before evaluation"));}
 if runtime.actor.is_some()&&mode==Mode::Snippet{return Err(error("entry","E_ENTRY","Actor selection requires a complete program"));}
 if ast.items.iter().any(|item|match item{Item::Function(function)=>function.name.starts_with(ENTRY_ACTOR),Item::Actor(actor)=>actor.name.starts_with(ENTRY_ACTOR)}){
  return Err(error("entry","E_ENTRY","reserved dynamic entry name"));
 }
 if runtime.max_actors==0{
  return Err(error("arguments","E_ARGUMENTS","Actor capacity must be >= 1"));
 }
 if runtime.shutdown_grace.is_zero()||runtime.shutdown_grace>Duration::from_secs(600){return Err(error("arguments","E_ARGUMENTS","shutdown grace must be 1ms..600s"));}
 let selected_actor=if let Some(selected)=&runtime.actor{let(program,actor)=celc_mir::monomorphize::nominal::actor_entry(&ast,&selected.actor).map_err(|e|error("entry","E_ACTOR",e.0))?;ast=program;Some(actor)}else{None};
 let local=celc_actor::local_actor::prepare(&ast).map_err(|e|error("actor","E_ACTOR_LANGUAGE",e.0))?;
 ast=local.program().clone();
 let (actor_name,handler_name)=if let Some(selected)=&runtime.actor{
  (selected_actor.unwrap(),selected.handler.clone())
 }else{
  if mode==Mode::Snippet{
   let typed=builtins::inject(&ast).map_err(|e|error("type","E_BUILTIN",e.0))?;
   let output=celc_hir::infer_async_tail(&typed,entry).map_err(|errors|errors.into_iter()
    .map(Diagnostic::from_hir).collect::<Vec<_>>())?;
   if let Some(Item::Function(function))=ast.items.iter_mut().find(|item|matches!(item,Item::Function(function) if function.name==entry)){function.output=output;}
  }
  let function=ast.items.iter().find_map(|item|match item{Item::Function(function) if function.name==entry=>Some(function.clone()),_=>None})
   .ok_or_else(||error("entry","E_ENTRY","missing async entry"))?;
  if !function.params.is_empty()||!function.type_params.is_empty(){
   return Err(error("entry","E_ENTRY","managed main must be parameterless and concrete"));
  }
  ast.items.push(entry_actor(ENTRY_ACTOR,function));
  (ENTRY_ACTOR.into(),"Execute".into())
 };
 let managed=!build&&runtime.service_update.is_none();
 let compile_plan=if managed{Plan::compile_managed}else{Plan::compile};
 let plan=Arc::new(compile_plan(&ast,&actor_name,image.state_schema).map_err(|fault|error("lower","E_ASYNC_MIR",celc_actor::local_actor::display_error(&format!("{fault:?}"))))?);
 let signature=plan.contract().handlers.iter().find(|handler|handler.name==handler_name)
  .or_else(||handler_name.parse::<u32>().ok().and_then(|id|plan.contract().handlers.iter().find(|handler|handler.id==id)))
  .ok_or_else(||error("entry","E_HANDLER",format!("unknown Handler {actor_name}.{handler_name}")))?;
 let arguments=runtime.actor.as_ref().map_or(&[][..],|entry|entry.arguments.as_slice());
 if arguments.len()!=signature.arguments.len(){return Err(error("entry","E_ARGUMENTS","Handler argument count differs from --arg count"));}
 let values=arguments.iter().zip(&signature.arguments).map(|(source,field)|constant(source,&field.shape)).collect::<Result<Vec<_>>>()?;
 let handler=signature.id;let result=signature.output.clone();
 let needs_local=plan.handler_program(handler).unwrap().functions().values().flat_map(|function|function.segments()).any(|segment|
  matches!(&segment.exit,SegmentExit::Await{callee,..} if builtins::is_local_actor(callee)));
 use cel_nested_vm::local_actor::Catalog;
 let compile_catalog=if managed{Catalog::compile_managed}else{Catalog::compile_unmanaged};
 let catalog=if needs_local||runtime.node.is_some()||runtime.service.is_some()||build{Some(Arc::new(compile_catalog(&local,Arc::clone(&image))
  .map_err(|fault|error("lower","E_ACTOR_CATALOG",celc_actor::local_actor::display_error(&format!("{fault:?}"))))?))}else{None};
 let catalog=if runtime.service.is_some(){Some(Arc::new(catalog.ok_or_else(||error("profile","E_SERVICE_CONFIG","service mode needs a local Actor catalog"))?.with_entry(actor_name.clone(),Arc::clone(&plan))))}else{catalog};
 // A service may select its local/remote backend from configuration. This
 // permits compiling the optional branch, as does explicit network I/O
 // permission. Only --node installs a transport driver or reads credentials.
 // Finite programs without either permission keep the static guard.
 validate_handlers(&plan,&[handler],&local,catalog.as_deref(),build||runtime.io.is_some(),build||runtime.node.is_some()||runtime.service.is_some()||runtime.io.is_some())?;
 let service=runtime.service.as_ref().map(|service|{
  if mode==Mode::Snippet||runtime.actor.is_some(){return Err(error("arguments","E_SERVICE_CONFIG","service mode requires a program entry without --actor"));}
  if service.request_timeout.is_zero()||service.request_timeout>Duration::from_secs(86400){return Err(error("arguments","E_SERVICE_CONFIG","service request timeout must be 1ms..24h"));}
  let mut control_handlers=std::collections::BTreeSet::new();
  for selector in &service.control_handlers{
   let resolved=selector.rsplit_once("::").and_then(|(actor,name)|catalog.as_ref()?.plans().get(actor).and_then(|plan|plan.contract().handlers.iter().find(|h|h.name==name).map(|h|(plan.contract().actor_type_id,h.id))));
   let key=resolved.ok_or_else(||error("arguments","E_SERVICE_CONFIG",format!("unknown service control handler {selector}")))?;
   if !control_handlers.insert(key){return Err(error("arguments","E_SERVICE_CONFIG",format!("duplicate service control handler {selector}")));}
  }
  Ok(cel_nested_vm::scheduled_actor::ServicePolicy{control_handlers,request_timeout:service.request_timeout})
 }).transpose()?;
 Ok((Prepared{plan,handler,arguments:values,result,catalog,image,service},ast))
}
fn entry_actor(name:&str,mut function:Function)->Item{
 function.is_async=true;
 function.name="Execute".into();function.message_id=Some(1);function.public=false;
 Item::Actor(Actor{name:name.into(),type_params:Vec::new(),type_bounds:Vec::new(),where_clause:vec![],state_version:None,params:Vec::new(),state:Vec::new(),
  handlers:vec![function],upgrades:Vec::new()})
}
pub(super) fn prepare_shell(local:&celc_actor::local_actor::Prepared,mut program:Program,entry:&Function,allow_io:bool,allow_node:bool)->Result<Prepared>{
 use cel_nested_vm::scheduled_actor::SHELL_ENTRY_ACTOR;
 let image=Arc::new(CodeImage::new(1,[0;32],1,()));
 program.items.push(entry_actor(SHELL_ENTRY_ACTOR,entry.clone()));
 let plan=Arc::new(Plan::compile(&program,SHELL_ENTRY_ACTOR,image.state_schema)
  .map_err(|fault|error("lower","E_ASYNC_MIR",celc_actor::local_actor::display_error(&format!("{fault:?}"))))?);
 let signature=&plan.contract().handlers[0];
 let (handler,result)=(signature.id,signature.output.clone());
 let catalog=Arc::new(cel_nested_vm::local_actor::Catalog::compile_shell(local,Arc::clone(&image))
  .map_err(|fault|error("lower","E_ACTOR_CATALOG",celc_actor::local_actor::display_error(&format!("{fault:?}"))))?);
 validate_handlers(&plan,&[handler],local,Some(&catalog),allow_io,allow_node)?;
 Ok(Prepared{plan,handler,arguments:Vec::new(),result,catalog:Some(catalog),image,service:None})
}
pub(crate) fn validate_handlers(plan:&Arc<Plan>,handlers:&[u32],local:&celc_actor::local_actor::Prepared,catalog:Option<&cel_nested_vm::local_actor::Catalog>,allow_io:bool,allow_node:bool)->Result<()>{
 let mut queue=handlers.iter().map(|handler|(Arc::clone(plan),*handler)).collect::<Vec<_>>();let mut checked=HashSet::new();
 while let Some((current,handler))=queue.pop(){
 if !checked.insert((current.contract().actor_type_id,handler)){continue;}
 let program=current.handler_program(handler).unwrap();
 for function in program.functions().values(){
 for segment in function.segments(){
  if !allow_io&&segment.function.blocks.iter().flat_map(|block|&block.operations).any(|op|
   matches!(op,celc_mir::nested::Op::Call{name,..} if celc_async_mir::owned::inline_packet4_callee(name).is_some())){
   return Err(error("profile","E_IO_DISABLED","standard I/O is disabled"));
  }
  if let SegmentExit::Await{callee,..}=&segment.exit{
   if builtins::is_local_actor(callee){
    let operation=local.operations().get(callee).ok_or_else(||error("actor","E_ACTOR_OPERATION","unknown generated Actor operation"))?;
    if celc_actor::local_actor::is_remote_operation(operation.kind){
     if !allow_node{return Err(error("profile","E_NODE_DISABLED","remote Actor operations require explicit node configuration"));}
     if let Some(handler)=operation.handler{
      let contract=catalog.and_then(|catalog|catalog.plans().get(&operation.actor)).ok_or_else(||error("actor","E_ACTOR_CATALOG","remote Actor contract missing"))?;
      validate_remote_handler(contract.contract(),handler)?;
     }
     continue;
    }
    if matches!(operation.kind,celc_actor::local_actor::Kind::Receive|celc_actor::local_actor::Kind::Post){continue;}
    if let Some(handler)=operation.handler{
     let target=catalog.and_then(|catalog|catalog.plans().get(&operation.actor)).ok_or_else(||error("actor","E_ACTOR_CATALOG","Actor plan missing"))?;
     queue.push((Arc::clone(target),handler));
    }
   }else if !builtins::is_builtin(callee)&&!program.functions().contains_key(callee){return Err(error("profile","E_UNHANDLED_AWAIT",format!("dynamic entry has no driver for async callee {callee}")));}
   if (builtins::is_io(callee)||builtins::is_socket_control(callee))&&!allow_io{return Err(error("profile","E_IO_DISABLED","standard I/O is disabled"));}
  }
 }
 }
 }
 Ok(())
}
pub(crate) fn validate_remote_handler(contract:&celc_actor::nested_contract::ActorTypeContract,handler:u32)->Result<()>{
 remote_handler_signature(contract,handler).map(|_|())
}
pub(crate) fn remote_handler_signature(contract:&celc_actor::nested_contract::ActorTypeContract,handler:u32)->Result<&celc_actor::nested_contract::HandlerContract>{
 let signature=contract.handlers.iter().find(|candidate|candidate.id==handler).ok_or_else(||error("profile","E_REMOTE_SCHEMA","unknown remote Handler"))?;
 if signature.arguments.iter().any(|field|celc_actor::local_actor::is_reference(&field.shape))||signature.output.as_ref().is_some_and(celc_actor::local_actor::is_reference){
  return Err(error("profile","E_REMOTE_CAPABILITY","remote Handler arguments/results cannot contain runtime capabilities"));
 }Ok(signature)
}
pub(crate) fn constant(source:&str,shape:&ValueShape)->Result<Value>{
 if celc_actor::local_actor::is_reference(shape){return Err(error("arguments","E_ARGUMENT_TYPE","Actor capabilities must originate inside the current runtime"));}
 crate::check_source(source)?;
 let parsed=celc_parser::parse(&format!("__cel_argument() -> {source}."))
  .map_err(|errors|error("arguments","E_ARGUMENTS",errors.into_iter().map(|e|e.message).collect::<Vec<_>>().join("; ")))?;
 let [Item::Function(function)]=parsed.items.as_slice() else{return Err(error("arguments","E_ARGUMENTS","--arg must be one constant expression"));};
 let [Statement::Expr(expression)]=function.body.as_slice() else{return Err(error("arguments","E_ARGUMENTS","--arg must be one constant expression"));};
 constant_expression(expression,shape)
}
pub(crate) fn constant_expression(expression:&celc_parser::Expr,shape:&ValueShape)->Result<Value>{
 if celc_actor::local_actor::is_reference(shape){return Err(error("arguments","E_ARGUMENT_TYPE","Actor capabilities cannot be imported as request constants"));}
 value_wire::constant_value(shape,expression).map_err(|e|error("arguments","E_ARGUMENT_TYPE",e.0))
}
fn ast_mentions_io(ast:&Program)->bool{
 fn check_expr(e:&celc_parser::Expr,found:&mut bool){
  if *found{return;}
  if let celc_parser::Expr::Call{callee,..}=e{
   if let Some(name)=celc_parser::runtime_primitives::direct_callee(callee){
    if builtins::is_io(name)||builtins::is_socket_control(name)||name.starts_with("std::net::")||name.starts_with("std::udp::")||name.starts_with("std::store::")||name.starts_with("std::ws::")||name.starts_with("std::http2::")||name.starts_with("std::http3::"){
     *found=true;return;
    }
   }
  }
  let mut c=e.clone();
  celc_parser::ast_walk::children(&mut c,&mut |ch|check_expr(ch,found));
 }
 fn check_block(b:&[Statement],found:&mut bool){
  let mut c=b.to_vec();
  celc_parser::ast_walk::block(&mut c,&mut |e|check_expr(e,found));
 }
 let mut found=false;
 for it in &ast.items{
  match it{
   Item::Function(f)=>check_block(&f.body,&mut found),
   Item::Actor(a)=>{
    for sf in &a.state{check_expr(&sf.initial,&mut found);}
    for h in &a.handlers{check_block(&h.body,&mut found);}
   }
  }
  if found{return true;}
 }
 false
}

fn try_prepare_proc(
 ast:&Program,
 mode:Mode,
 entry:&str,
 runtime:&Runtime,
 image:Arc<CodeImage>,
)->Result<Option<(cel_nested_vm::proc_engine::PreparedProcProgram,Program)>>{
 if runtime.actor.is_some()||runtime.service.is_some()||runtime.node.is_some()||runtime.service_update.is_some(){
  return Ok(None);
 }
 let mut actor_lowered:Option<Program>=None;
 if !celc_actor::proc_lower::has_source_proc_ops(ast)&&!celc_actor::proc_lower::uses_proc_runtime(ast){
  let has_valid_entry=ast.items.iter().any(|it|matches!(it,Item::Function(f) if f.name==entry&&f.params.is_empty()&&f.type_params.is_empty()))
   &&!ast.items.iter().any(|it|match it{Item::Function(f)=>f.name.starts_with(ENTRY_ACTOR),Item::Actor(a)=>a.name.starts_with(ENTRY_ACTOR)});
  if has_valid_entry
   && ast.imports.is_empty()
   && ast.items.iter().any(|it|matches!(it,Item::Actor(_)))
   && (runtime.io.is_some() || !ast_mentions_io(ast))
   && celc_actor::local_actor::prepare(ast).is_ok()
  {
   actor_lowered=celc_actor::actor_to_proc::try_lower_actors_to_proc(ast);
  }
  if actor_lowered.is_none(){
   return Ok(None);
  }
 }
 let is_actor_lowered=actor_lowered.is_some();
 let ast=actor_lowered.as_ref().unwrap_or(ast);
 if !ast.imports.is_empty(){return Err(error("link","E_IMPORTS","link async imports before evaluation"));}
 if runtime.schema_version==0{return Err(error("arguments","E_SCHEMA_VERSION","Schema version must be positive"));}
 if runtime.max_actors==0{return Err(error("arguments","E_ARGUMENTS","Actor capacity must be >= 1"));}
 if runtime.shutdown_grace.is_zero()||runtime.shutdown_grace>Duration::from_secs(600){
  return Err(error("arguments","E_ARGUMENTS","shutdown grace must be 1ms..600s"));
 }
 let local=match celc_actor::local_actor::prepare(ast){
  Ok(l)=>l,
  Err(_) if is_actor_lowered=>return Ok(None),
  Err(e)=>return Err(error("actor","E_ACTOR_LANGUAGE",e.0)),
 };
 if !local.actors().is_empty(){
  return Ok(None);
 }
 let mut lowered=local.program().clone();
 if mode==Mode::Snippet{
  let typed=builtins::inject(&lowered).map_err(|e|error("type","E_BUILTIN",e.0))?;
  let output=celc_hir::infer_async_tail(&typed,entry).map_err(|errors|errors.into_iter()
   .map(Diagnostic::from_hir).collect::<Vec<_>>())?;
  if let Some(Item::Function(function))=lowered.items.iter_mut().find(|item|matches!(item,Item::Function(function) if function.name==entry)){
   function.output=output;
  }
 }
 let compiled=match cel_nested_vm::proc_engine::PreparedProcProgram::compile(&lowered,entry,image){
  Ok(c)=>c,
  Err(_) if is_actor_lowered=>return Ok(None),
  Err(msg)=>return Err(error("lower","E_ASYNC_MIR",celc_actor::local_actor::display_error(&msg))),
 };
 Ok(Some((compiled,lowered)))
}

pub(super) fn execute(ast:Program,mode:Mode,entry:&str,mut options:Options,mut runtime:Runtime)->Result<Execution>{
 let image=Arc::new(CodeImage::new(1,[0;32],runtime.schema_version.max(1),()));
 if runtime.schema_version==0{return Err(error("arguments","E_SCHEMA_VERSION","Schema version must be positive"));}
 if let Some((proc_prog,_))=try_prepare_proc(&ast,mode,entry,&runtime,image)?{
  let result_type=proc_prog.result_shape().cloned();
  if runtime.check_only{
   return Ok(Execution{outcome:empty_outcome(),result_type,checked_only:true});
  }
  let _signals=if runtime.handle_signals{
   let guard=crate::shutdown_signals::Guard::install().map_err(|message|error("runtime","E_SIGNAL",message))?;
   runtime.process=runtime.process.with_shutdown_signal(crate::shutdown_signals::flag());Some(guard)
  }else{None};
  if options.deadline.is_none(){
   options.deadline=Some(Instant::now()+Duration::from_secs(30));
  }
  let mut stopping=None;
  let control=||{
   if options.cancel.as_ref().is_some_and(|flag|flag.load(Ordering::Acquire)){
    Some(cel_nested_vm::eval::Error::Cancelled)
   }else{
    let now=Instant::now();
    if runtime.process.requested()&&stopping.is_none(){stopping=Some(now+runtime.shutdown_grace);}
    if stopping.is_some_and(|deadline|now>=deadline){Some(cel_nested_vm::eval::Error::ShutdownTimeout)}
    else if options.deadline.is_some_and(|deadline|now>=deadline){Some(cel_nested_vm::eval::Error::DeadlineExceeded)}
    else{None}
   }
  };
  let shared_output=(options.max_output_bytes<usize::MAX)
   .then(||Arc::new(owned_async::OutputBudget::new(options.max_output_bytes)));
  let frame_opts=owned_async::Options{
   deadline:options.deadline,
   cancel:options.cancel.clone(),
   max_depth:options.max_depth,
   max_memory_bytes:options.max_memory_bytes,
   max_output_bytes:options.max_output_bytes,
   shared:None,
   shared_output,
  };
  let (reply,output,stats,err)=cel_nested_vm::proc_engine::execute_prepared_with_io(
   &proc_prog,
   runtime.schedulers.max(1),
   runtime.max_actors.max(65_536),
   frame_opts,
   runtime.io.clone(),
   control,
  );
  return Ok(Execution{
   outcome:Outcome{reply,output,stats,error:err},
   result_type,
   checked_only:false,
  });
 }
 let prepared=prepare(ast,mode,entry,&runtime)?;
 execute_prepared(prepared,options,runtime)
}
fn execute_prepared(mut prepared:Prepared,mut options:Options,mut runtime:Runtime)->Result<Execution>{
 let mut updates=crate::service_update::Watch::new(&runtime,&options)?;
 if runtime.check_only{if let Some(watch)=&mut updates{watch.check(&prepared)?;}}
 if runtime.check_only{return Ok(Execution{outcome:empty_outcome(),result_type:prepared.result,checked_only:true});}
 let _signals=if runtime.handle_signals{
  let guard=crate::shutdown_signals::Guard::install().map_err(|message|error("runtime","E_SIGNAL",message))?;
  runtime.process=runtime.process.with_shutdown_signal(crate::shutdown_signals::flag());Some(guard)
 }else{None};
 // A default total deadline bounds passive waits as well as active fuel.
 if options.deadline.is_none()&&prepared.service.is_none(){options.deadline=Some(Instant::now()+Duration::from_secs(30));}
 let mut outcome=empty_outcome();
 let mut stopping=None;
 let mut control=||{
  if options.cancel.as_ref().is_some_and(|flag|flag.load(Ordering::Acquire)){Some(cel_nested_vm::eval::Error::Cancelled)}
  else{
   let now=Instant::now();
   if runtime.process.requested()&&stopping.is_none(){stopping=Some(now+runtime.shutdown_grace);}
   if stopping.is_some_and(|deadline|now>=deadline){Some(cel_nested_vm::eval::Error::ShutdownTimeout)}
   else if options.deadline.is_some_and(|deadline|now>=deadline){Some(cel_nested_vm::eval::Error::DeadlineExceeded)}else{None}
  }
 };
 if let Some(error)=control(){outcome.error=Some(error);return Ok(Execution{outcome,result_type:prepared.result,checked_only:false});}
 let node=runtime.node.as_ref().map(|config|config.start().map_err(|e|error("node","E_NODE_START",format!("node {} -> {} via discovery {}: {e}",config.name,config.peer,config.discovery)))).transpose()?;
 let node_diagnostics=runtime.service_status_interval.and_then(|_|node.as_ref().zip(runtime.node.as_ref()).map(|(node,config)|crate::node_status::Source::new(node,config,"")));
 let mut vm=Vm::new(runtime.schedulers.max(1),4096).map_err(|e|error("runtime","E_VM",format!("{e:?}")))?;
 let shared=if prepared.service.is_some(){
  Some(Arc::new(owned_async::SharedBudget::service_control(options.max_output_bytes)))
 }else{
  (prepared.catalog.is_some()&&runtime.node.is_some())
   .then(||Arc::new(owned_async::SharedBudget::new(options.max_output_bytes)))
 };
 let shared_output=(shared.is_none()&&prepared.catalog.is_some())
  .then(||Arc::new(owned_async::OutputBudget::new(options.max_output_bytes)));
 let config=Config{service:prepared.service.clone(),process:runtime.process.clone(),max_actors:if prepared.catalog.is_some(){runtime.max_actors}else{1},frame:owned_async::Options{deadline:options.deadline,cancel:None,
  max_depth:options.max_depth,max_memory_bytes:options.max_memory_bytes,max_output_bytes:options.max_output_bytes,shared:shared.clone(),shared_output:shared_output.clone()},..Default::default()};
 let io_root=runtime.io.as_ref().map(|io|io.root.clone());
 let service=if let Some(catalog)=&prepared.catalog{Service::attach_local_with_node(&vm,config,Arc::clone(catalog),runtime.mailbox_capacity,runtime.io,node)}else{match runtime.io{
  Some(io)=>Service::attach_with_io(&vm,config,io),None=>Service::attach(&vm,config),
 }}.map_err(|e|error("runtime","E_VM",format!("{e:?}")))?;
 let observer=crate::code_server::attach_with_ccm(&service,&runtime.code_path,runtime.code_root.clone(),io_root,runtime.code_modules.clone(),runtime.package_modules.clone(),runtime.package_ccm_modules.clone(),runtime.application.clone());
 observer.start_configured(runtime.observer)?;
 if runtime.service_status_interval.is_some(){service.enable_events();}
 let actor=service.spawn(Arc::clone(&prepared.plan),Arc::clone(&prepared.image),1)
  .map_err(|e|error("runtime","E_ACTOR",format!("{e:?}")))?;
 let arguments=std::mem::take(&mut prepared.arguments);
 let call=if prepared.service.is_none()&&prepared.catalog.is_some()&&runtime.node.is_none(){
  // This local managed evaluation waits for its reply below. Use the bounded
  // first slice on this thread so short handlers avoid a worker round trip.
  actor.try_call_inline(prepared.handler,arguments)
 }else{
  actor.try_call(prepared.handler,arguments)
 }.map_err(|e|error("admission","E_ARGUMENTS",format!("{:?}",e.fault)))?;
 let mut status=runtime.service_status_interval.map(crate::service_status::Watch::new);
 if let Some(status)=&mut status{status.emit("service_started",&service,(&prepared).into(),None);}
 if let(Some(status),Some(node))=(&mut status,node_diagnostics){status.attach_node(node);}
 loop{
  if let Some(error)=control(){call.cancel();outcome.error=Some(error);break;}
  if runtime.process.requested(){updates=None;}
  if let Some(watch)=&mut updates{if let Some(report)=watch.poll(&service,&mut prepared){crate::cli::service_publication_report(report);}}
  if let Some(status)=&mut status{status.poll(&service,(&prepared).into(),runtime.process.requested());}
  if let Some(error)=control(){call.cancel();outcome.error=Some(error);break;}
  let timeout=options.deadline.map_or(Duration::from_millis(10),|deadline|deadline.saturating_duration_since(Instant::now()).min(Duration::from_millis(10)));
  match call.receiver().recv_timeout(timeout){
   Ok(Ok(wire))=>{
    if let Some(shape)=&prepared.result{
     match celc_actor::nested_contract::decode_typed(shape,&wire){
      Ok(value)=>outcome.reply=Some(value),Err(e)=>outcome.error=Some(cel_nested_vm::eval::Error::InvalidValue(e.0)),
     }
    }
    break;
   },
   Ok(Err(fault))=>{outcome.error=Some(fault.into());break;},
   Err(RecvTimeoutError::Timeout)=>{},
   Err(RecvTimeoutError::Disconnected)=>{outcome.error=Some(cel_nested_vm::eval::Error::Cancelled);break;},
  }
 }
 if let Some(status)=&mut status{status.poll(&service,(&prepared).into(),runtime.process.requested());}
 let report=call.report();
 if prepared.catalog.is_some(){
  while outcome.error.is_none()&&(service.pending()>0||service.local_stats().is_some_and(|stats|stats.inflight>0)){
   if let Some(error)=control(){outcome.error=Some(error);break;}
   if let Some(fault)=service.local_stats().and_then(|stats|stats.first_failure){outcome.error=Some(fault.into());break;}
   if let Some(fault)=shared.as_ref().and_then(|shared|shared.failure()){outcome.error=Some(fault.into());break;}
   if shared_output.as_ref().is_some_and(|budget|budget.exceeded()){
    outcome.error=Some(cel_nested_vm::eval::Error::OutputExceeded);break;
   }
   std::thread::sleep(Duration::from_millis(5));
  }
  if let Some((report,stats))=service.shutdown_local_report(report){
   outcome.stats=report.stats;outcome.output=report.output;
   if outcome.error.is_none(){outcome.error=stats.first_failure.map(Into::into);}
  }
  if let Some(shared)=shared{if outcome.error.is_none(){outcome.error=shared.failure().map(Into::into);}}
  if outcome.error.is_none()&&shared_output.as_ref().is_some_and(|budget|budget.exceeded()){
   outcome.error=Some(cel_nested_vm::eval::Error::OutputExceeded);
  }
 }else{outcome.stats=report.stats;outcome.output=report.output;service.shutdown();}
 vm.shutdown();
 if let Some(status)=&mut status{status.events(&service,(&prepared).into());}
 if let Some(status)=&mut status{status.emit("service_stopped",&service,(&prepared).into(),outcome.error.as_ref());}
 Ok(Execution{outcome,result_type:prepared.result,checked_only:false})
}

pub(crate) enum CompiledManaged {
 Proc(std::sync::Arc<cel_nested_vm::proc_engine::PreparedProcProgram>),
 Async(Prepared),
}
pub(crate) fn compile_managed_entry(ast:Program,mode:Mode,entry:&str,runtime:&Runtime)->Result<CompiledManaged>{
 let image=Arc::new(CodeImage::new(1,[0;32],runtime.schema_version.max(1),()));
 if runtime.schema_version==0{return Err(error("arguments","E_SCHEMA_VERSION","Schema version must be positive"));}
 if let Some((proc_prog,_))=try_prepare_proc(&ast,mode,entry,runtime,image)?{
  return Ok(CompiledManaged::Proc(Arc::new(proc_prog)));
 }
 Ok(CompiledManaged::Async(prepare(ast,mode,entry,runtime)?))
}
pub(crate) fn execute_compiled_managed(compiled:&CompiledManaged,mut options:Options,mut runtime:Runtime)->Result<Execution>{
 match compiled{
  CompiledManaged::Proc(proc_prog)=>{
   let result_type=proc_prog.result_shape().cloned();
   if runtime.check_only{
    return Ok(Execution{outcome:empty_outcome(),result_type,checked_only:true});
   }
   let _signals=if runtime.handle_signals{
    let guard=crate::shutdown_signals::Guard::install().map_err(|message|error("runtime","E_SIGNAL",message))?;
    runtime.process=runtime.process.with_shutdown_signal(crate::shutdown_signals::flag());Some(guard)
   }else{None};
   if options.deadline.is_none(){
    options.deadline=Some(Instant::now()+Duration::from_secs(30));
   }
   let mut stopping=None;
   let control=||{
    if options.cancel.as_ref().is_some_and(|flag|flag.load(Ordering::Acquire)){
     Some(cel_nested_vm::eval::Error::Cancelled)
    }else{
     let now=Instant::now();
     if runtime.process.requested()&&stopping.is_none(){stopping=Some(now+runtime.shutdown_grace);}
     if stopping.is_some_and(|deadline|now>=deadline){Some(cel_nested_vm::eval::Error::ShutdownTimeout)}
     else if options.deadline.is_some_and(|deadline|now>=deadline){Some(cel_nested_vm::eval::Error::DeadlineExceeded)}
     else{None}
    }
   };
   let shared_output=(options.max_output_bytes<usize::MAX)
    .then(||Arc::new(owned_async::OutputBudget::new(options.max_output_bytes)));
   let frame_opts=owned_async::Options{
    deadline:options.deadline,
    cancel:options.cancel.clone(),
    max_depth:options.max_depth,
    max_memory_bytes:options.max_memory_bytes,
    max_output_bytes:options.max_output_bytes,
    shared:None,
    shared_output,
   };
   let (reply,output,stats,err)=cel_nested_vm::proc_engine::execute_prepared_with_io(
    proc_prog,
    runtime.schedulers.max(1),
    runtime.max_actors.max(65_536),
    frame_opts,
    runtime.io.clone(),
    control,
   );
   Ok(Execution{
    outcome:Outcome{reply,output,stats,error:err},
    result_type,
    checked_only:false,
   })
  }
  CompiledManaged::Async(prepared)=>execute_prepared(prepared.clone(),options,runtime),
 }
}

fn resolve_linked_entry_name(ast: &Program, entry: &str) -> Option<String> {
    if ast
        .items
        .iter()
        .any(|it| matches!(it, Item::Function(f) if f.name == entry && f.params.is_empty() && f.type_params.is_empty()))
    {
        return Some(entry.to_owned());
    }
    let suffix = format!("__{entry}");
    ast.items.iter().find_map(|it| match it {
        Item::Function(f) if f.params.is_empty() && f.type_params.is_empty() && f.name.ends_with(&suffix) => {
            Some(f.name.clone())
        }
        _ => None,
    })
}

fn try_prepare_proc_multi(
    ast: &Program,
    entries: &[String],
    runtime: &Runtime,
    image: Arc<CodeImage>,
) -> Result<Option<Vec<cel_nested_vm::proc_engine::PreparedProcProgram>>> {
    if entries.is_empty()
        || runtime.actor.is_some()
        || runtime.service.is_some()
        || runtime.node.is_some()
        || runtime.service_update.is_some()
    {
        return Ok(None);
    }
    let mut actor_lowered: Option<Program> = None;
    if !celc_actor::proc_lower::has_source_proc_ops(ast)
        && !celc_actor::proc_lower::uses_proc_runtime(ast)
    {
        let all_valid = entries.iter().all(|entry| {
            ast.items.iter().any(|it| {
                matches!(it, Item::Function(f) if &f.name == entry && f.params.is_empty() && f.type_params.is_empty())
            })
        }) && !ast.items.iter().any(|it| match it {
            Item::Function(f) => f.name.starts_with(ENTRY_ACTOR),
            Item::Actor(a) => a.name.starts_with(ENTRY_ACTOR),
        });
        if all_valid
            && ast.imports.is_empty()
            && ast.items.iter().any(|it| matches!(it, Item::Actor(_)))
            && (runtime.io.is_some() || !ast_mentions_io(ast))
            && celc_actor::local_actor::prepare(ast).is_ok()
        {
            actor_lowered = celc_actor::actor_to_proc::try_lower_actors_to_proc(ast);
        }
        if actor_lowered.is_none() {
            return Ok(None);
        }
    }
    let is_actor_lowered = actor_lowered.is_some();
    let ast = actor_lowered.as_ref().unwrap_or(ast);
    if !ast.imports.is_empty() {
        return Err(error("link", "E_IMPORTS", "link async imports before evaluation"));
    }
    let local = match celc_actor::local_actor::prepare(ast) {
        Ok(l) => l,
        Err(_) if is_actor_lowered => return Ok(None),
        Err(e) => return Err(error("actor", "E_ACTOR_LANGUAGE", e.0)),
    };
    if !local.actors().is_empty() {
        return Ok(None);
    }
    let lowered = local.program();
    match cel_nested_vm::proc_engine::PreparedProcProgram::compile_multi(lowered, entries, image) {
        Ok(list) => Ok(Some(list)),
        Err(_) if is_actor_lowered => Ok(None),
        Err(msg) => Err(error("lower", "E_ASYNC_MIR", celc_actor::local_actor::display_error(&msg))),
    }
}

pub(crate) fn compile_managed_test_entries(
    ast: Program,
    entries: &[String],
    runtime: &Runtime,
) -> Result<std::collections::HashMap<String, CompiledManaged>> {
    let image = Arc::new(CodeImage::new(1, [0; 32], runtime.schema_version.max(1), ()));
    if runtime.schema_version == 0 {
        return Err(error("arguments", "E_SCHEMA_VERSION", "Schema version must be positive"));
    }
    let mut resolved = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some(sym) = resolve_linked_entry_name(&ast, entry) else {
            return Err(error("entry", "E_ENTRY", format!("missing test entry `{entry}`")));
        };
        resolved.push(sym);
    }
    if let Some(proc_progs) = try_prepare_proc_multi(&ast, &resolved, runtime, Arc::clone(&image))? {
        return Ok(entries
            .iter()
            .cloned()
            .zip(proc_progs.into_iter().map(|p| CompiledManaged::Proc(Arc::new(p))))
            .collect());
    }
    if !ast.imports.is_empty() {
        return Err(error("link", "E_IMPORTS", "link async imports before evaluation"));
    }
    if ast.items.iter().any(|item| match item {
        Item::Function(function) => function.name.starts_with(ENTRY_ACTOR),
        Item::Actor(actor) => actor.name.starts_with(ENTRY_ACTOR),
    }) {
        return Err(error("entry", "E_ENTRY", "reserved dynamic entry name"));
    }
    let local = celc_actor::local_actor::prepare(&ast)
        .map_err(|e| error("actor", "E_ACTOR_LANGUAGE", e.0))?;
    let base_ast = local.program();
    let shared_catalog = if !local.actors().is_empty() {
        Some(Arc::new(
            cel_nested_vm::local_actor::Catalog::compile_managed(&local, Arc::clone(&image))
                .map_err(|fault| {
                    error(
                        "lower",
                        "E_ACTOR_CATALOG",
                        celc_actor::local_actor::display_error(&format!("{fault:?}")),
                    )
                })?,
        ))
    } else {
        None
    };

    let mut out = std::collections::HashMap::with_capacity(entries.len());
    for (orig_name, sym_name) in entries.iter().zip(resolved.iter()) {
        let function = base_ast
            .items
            .iter()
            .find_map(|item| match item {
                Item::Function(f) if &f.name == sym_name => Some(f.clone()),
                _ => None,
            })
            .ok_or_else(|| error("entry", "E_ENTRY", "missing async entry"))?;
        let mut entry_ast = base_ast.clone();
        entry_ast.items.push(entry_actor(ENTRY_ACTOR, function));
        let plan = Arc::new(
            Plan::compile_managed(&entry_ast, ENTRY_ACTOR, image.state_schema).map_err(|fault| {
                error(
                    "lower",
                    "E_ASYNC_MIR",
                    celc_actor::local_actor::display_error(&format!("{fault:?}")),
                )
            })?,
        );
        let signature = plan
            .contract()
            .handlers
            .iter()
            .find(|h| h.name == "Execute")
            .ok_or_else(|| error("entry", "E_HANDLER", "unknown Handler Execute"))?;
        let handler = signature.id;
        let result = signature.output.clone();
        let needs_local = plan
            .handler_program(handler)
            .unwrap()
            .functions()
            .values()
            .flat_map(|function| function.segments())
            .any(|segment| {
                matches!(&segment.exit, SegmentExit::Await { callee, .. } if builtins::is_local_actor(callee))
            });
        let catalog = if needs_local {
            shared_catalog.clone()
        } else {
            None
        };
        validate_handlers(
            &plan,
            &[handler],
            &local,
            catalog.as_deref(),
            runtime.io.is_some(),
            runtime.io.is_some(),
        )?;
        out.insert(
            orig_name.clone(),
            CompiledManaged::Async(Prepared {
                plan,
                handler,
                arguments: Vec::new(),
                result,
                catalog,
                image: Arc::clone(&image),
                service: None,
            }),
        );
    }
    Ok(out)
}
