//! Serialized resident Actor requests. Source/metadata compile once; each
//! request gets a fresh budget inherited by its descendant Actor messages.
//! Only a quiescent group advances to the next request; failed requests cancel
//! their own frames while retaining previously committed Actor state.
use std::sync::{Arc,atomic::Ordering,mpsc::{RecvTimeoutError,TryRecvError}};
use std::time::{Duration,Instant};
use cel_code_lifetime::CodeImage;
use cel_nested_vm::{async_actor::{CallReport,Plan as ActorPlan},local_actor::Catalog,scheduled_actor::{Call,LocalCall,Service,Config as ServiceConfig,ScheduledActor},owned_async};
use cel_runtime::Vm;
use celc_mir::sum_layout::{Value,ValueShape};
use celc_parser::{Item,Statement,Expr};
use crate::{Diagnostic,Execution,Options,Runtime,Result};
#[path="resident_publish.rs"] mod publish;
pub use publish::{PreparedPublication,Publication};
#[path="resident_cohort.rs"] mod cohort;
pub use cohort::{PublicationCohort,PublicationGroup,CohortMember,RemoteContinuation};
fn error(stage:&'static str,code:&str,message:impl Into<String>)->Vec<Diagnostic>{vec![Diagnostic::new(stage,code,message)]}
fn fault(message:impl Into<String>)->cel_nested_vm::eval::Error{cel_nested_vm::eval::Error::InvalidValue(message.into())}
#[derive(Clone,Debug)]
pub struct Config{pub options:Options,pub runtime:Runtime,pub request_timeout:Duration,pub attached_node:bool}
impl Default for Config{fn default()->Self{Self{options:Options::default(),runtime:Runtime::default(),request_timeout:Duration::from_secs(30),attached_node:false}}}
#[derive(Clone)]
pub struct Plan{name:String,display_name:String,root:Arc<ActorPlan>,catalog:Arc<Catalog>,image:Arc<CodeImage>,config:Config}
struct Request{handler:u32,arguments:Vec<Value>,result:Option<ValueShape>}
enum RequestCall{Scalar(LocalCall),Portable(Call)}
impl RequestCall{
 fn cancel(&self){
  match self{Self::Scalar(call)=>call.cancel(),Self::Portable(call)=>call.cancel()}
 }
 fn report(&self)->CallReport{
  match self{Self::Scalar(call)=>call.report(),Self::Portable(call)=>call.report()}
 }
 fn receive(&self,shape:Option<&ValueShape>,deadline:Instant)
  ->std::result::Result<std::result::Result<Option<Value>,cel_nested_vm::eval::Error>,RecvTimeoutError>{
  fn receive<T>(receiver:&cel_nested_vm::ReplySlot<T>,deadline:Instant)->std::result::Result<T,RecvTimeoutError>{
   match receiver.try_recv(){
    Ok(reply)=>Ok(reply),
    Err(TryRecvError::Empty)=>receiver.recv_timeout(deadline.saturating_duration_since(Instant::now()).min(Duration::from_millis(10))),
    Err(TryRecvError::Disconnected)=>Err(RecvTimeoutError::Disconnected),
   }
  }
  match self{
   Self::Scalar(call)=>Ok(receive(call.receiver(),deadline)?.map_err(Into::into)),
   Self::Portable(call)=>Ok(receive(call.receiver(),deadline)?.map_err(Into::into).and_then(|wire|{
    shape.map(|shape|celc_actor::nested_contract::decode_typed(shape,&wire).map_err(|error|fault(error.0))).transpose()
   })),
  }
 }
}
impl Plan{
 pub fn compile(source:&str,actor:&str,config:Config)->Result<Self>{
  Self::compile_schema(source,actor,config,1)
 }
 /// Explicit contract schema for a client/service deployed against an
 /// already-published revision. This does not authenticate source code.
 pub fn compile_schema(source:&str,actor:&str,config:Config,schema:u32)->Result<Self>{
  Self::compile_named(source,"<source>",actor,config,schema)
 }
 pub(crate) fn compile_named(source:&str,file:&str,actor:&str,config:Config,schema:u32)->Result<Self>{
  if schema==0{return Err(error("arguments","E_SCHEMA_VERSION","Schema version must be positive"));}
  Self::compile_image(source,file,actor,config,Arc::new(CodeImage::new(1,[0;32],schema,())))
 }
 fn compile_image(source:&str,file:&str,actor:&str,config:Config,image:Arc<CodeImage>)->Result<Self>{
  Self::compile_image_aligned(source,file,actor,config,image,None)
 }
 pub(crate) fn compile_image_aligned(source:&str,file:&str,actor:&str,config:Config,image:Arc<CodeImage>,previous:Option<&Catalog>)->Result<Self>{
  crate::check_source(source)?;
  crate::service_status::validate_resident(&config.runtime)?;
  if let Some(node)=&config.runtime.node{node.validate().map_err(|e|error("arguments","E_NODE_CONFIG",e))?;}
  if config.attached_node&&config.runtime.node.is_some(){return Err(error("arguments","E_NODE_CONFIG","select owned or attached node context"));}
  if config.options.deadline.is_some(){return Err(error("arguments","E_ARGUMENTS","resident requests use request_timeout instead of an absolute options deadline"));}
  if config.runtime.async_snippet||config.runtime.actor.is_some()||config.runtime.service.is_some()||config.runtime.service_update.is_some()||config.runtime.max_actors==0||
   config.request_timeout<Duration::from_millis(1)||config.request_timeout>Duration::from_secs(86400)||config.runtime.shutdown_grace.is_zero()||config.runtime.shutdown_grace>Duration::from_secs(600){
   return Err(error("arguments","E_ARGUMENTS","invalid resident Actor configuration"));
  }
  let context=celc_parser::SourceContext{file,synthetic_prefix_bytes:0,snippet:false};
  let (ast,_)=celc_parser::parse_source(source,context,&[],&Default::default())
   .map_err(|errors|errors.into_iter().map(|e|Diagnostic::source("parse","E_PARSE",e.message,source,e.span)).collect::<Vec<_>>())?;
  Self::compile_parsed_image_aligned(ast,None,actor,config,image,previous)
 }
 pub(crate) fn compile_program_image_aligned(
  ast:celc_parser::Program,
  ccm_modules:Option<&std::collections::BTreeMap<String,Vec<u8>>>,
  actor:&str,
  config:Config,
  image:Arc<CodeImage>,
  previous:Option<&Catalog>,
 )->Result<Self>{
  crate::service_status::validate_resident(&config.runtime)?;
  if let Some(node)=&config.runtime.node{node.validate().map_err(|e|error("arguments","E_NODE_CONFIG",e))?;}
  if config.attached_node&&config.runtime.node.is_some(){return Err(error("arguments","E_NODE_CONFIG","select owned or attached node context"));}
  if config.options.deadline.is_some(){return Err(error("arguments","E_ARGUMENTS","resident requests use request_timeout instead of an absolute options deadline"));}
  if config.runtime.async_snippet||config.runtime.actor.is_some()||config.runtime.service.is_some()||config.runtime.service_update.is_some()||config.runtime.max_actors==0||
   config.request_timeout<Duration::from_millis(1)||config.request_timeout>Duration::from_secs(86400)||config.runtime.shutdown_grace.is_zero()||config.runtime.shutdown_grace>Duration::from_secs(600){
   return Err(error("arguments","E_ARGUMENTS","invalid resident Actor configuration"));
  }
  Self::compile_parsed_image_aligned(ast,ccm_modules,actor,config,image,previous)
 }
 fn compile_parsed_image_aligned(
  ast:celc_parser::Program,
  ccm_modules:Option<&std::collections::BTreeMap<String,Vec<u8>>>,
  actor:&str,
  mut config:Config,
  image:Arc<CodeImage>,
  previous:Option<&Catalog>,
 )->Result<Self>{
  if let Some(ccms)=ccm_modules{
   config.runtime.package_ccm_modules=Some(Arc::new(ccms.clone()));
  }
  let (ast,names)=config.runtime.code_path.directories(config.runtime.code_root.as_deref()).and_then(|paths|celc_project::link_code_image_with_ccm(ast,paths,ccm_modules)).map_err(|e|error("link","E_LINK",e.0))?;
  let entry_symbol=celc_project::resident_actor_symbol(actor,&names).map_err(|e|error("entry","E_ACTOR",e.0))?;
  config.runtime.code_modules=names.into();
  let display_name=actor.to_owned();
  let(mut ast,entry)=celc_mir::monomorphize::nominal::actor_entry(&ast,&entry_symbol).map_err(|e|error("entry","E_ACTOR",e.0))?;let actor=entry.as_str();
  if let Some(previous)=previous{previous.align_member_ids(&mut ast);}
  let local=celc_actor::local_actor::prepare(&ast).map_err(|e|error("actor","E_ACTOR_LANGUAGE",e.0))?;
  let catalog=Arc::new(Catalog::compile_managed(&local,Arc::clone(&image)).and_then(|catalog|catalog.with_member_history(previous))
   .map_err(|e|error("lower","E_ACTOR_CATALOG",celc_actor::local_actor::display_error(&format!("{e:?}"))))?);
  let root=catalog.plans().get(actor).cloned().ok_or_else(||error("entry","E_ACTOR","unknown resident Actor"))?;
  let handlers=root.contract().handlers.iter().map(|handler|handler.id).collect::<Vec<_>>();
  crate::asynchronous::validate_handlers(&root,&handlers,&local,Some(&catalog),config.runtime.io.is_some(),config.runtime.node.is_some()||config.attached_node||config.runtime.io.is_some())?;
  Ok(Self{name:actor.into(),display_name,root,catalog,image,config})
 }
 pub fn actor_name(&self)->&str{&self.display_name}
 pub fn contract(&self)->&celc_actor::nested_contract::ActorTypeContract{self.root.contract()}
 pub fn check_only(&self)->bool{self.config.runtime.check_only}
 pub fn handlers(&self)->Vec<(u32,String)>{self.root.contract().handlers.iter().map(|handler|(handler.id,handler.name.clone())).collect()}
 pub fn check_request(&self,source:&str)->Result<Option<ValueShape>>{Ok(self.request(source)?.result)}
 pub(crate) fn encode_request(&self,source:&str,serial:u128)->Result<(u32,Vec<u8>)>{let request=self.request(source)?;let payload=self.contract().encode_message(request.handler,serial,&request.arguments).map_err(|detail|error("request","E_SCHEMA",detail.0))?;Ok((request.handler,payload))}
 fn request(&self,source:&str)->Result<Request>{
  crate::check_source(source)?;
  let prefix="__cel_resident_request() ->\n";
  let ast=celc_parser::parse(&format!("{prefix}{source}\n."))
   .map_err(|errors|errors.into_iter().map(|e|Diagnostic::source("parse","E_PARSE",e.message,source,
    e.span.start.saturating_sub(prefix.len())..e.span.end.saturating_sub(prefix.len()))).collect::<Vec<_>>())?;
  let [Item::Function(function)]=ast.items.as_slice() else{return Err(error("request","E_REQUEST","expected Handler(constants)"));};
  let [Statement::Expr(Expr::Call{callee,arguments})]=function.body.as_slice() else{return Err(error("request","E_REQUEST","one request must be Handler(constants)"));};
  let name=match callee.as_ref(){Expr::Variable(name)=>name.clone(),Expr::Integer(id) if (0..=u32::MAX as i64).contains(id)=>id.to_string(),_=>return Err(error("request","E_REQUEST","Handler must be a name or stable ID"))};
  let handler=self.root.contract().handlers.iter().find(|handler|handler.name==name)
   .or_else(||name.parse::<u32>().ok().and_then(|id|self.root.contract().handlers.iter().find(|handler|handler.id==id)))
   .ok_or_else(||error("request","E_HANDLER","unknown Handler"))?;
  if arguments.len()!=handler.arguments.len(){return Err(error("request","E_ARGUMENTS","request argument count differs from Handler"));}
  let arguments=arguments.iter().zip(&handler.arguments).map(|(value,field)|crate::asynchronous::constant_expression(value,&field.shape)).collect::<Result<Vec<_>>>()?;
  Ok(Request{handler:handler.id,arguments,result:handler.output.clone()})
 }
 pub fn start(self)->Result<Session>{
  if self.config.runtime.check_only{return Err(error("arguments","E_CHECK_ONLY","a check-only service plan cannot start a VM"));}
  if self.config.runtime.process.requested(){return Err(error("runtime","E_SHUTTING_DOWN","cannot start a resident service after shutdown was requested"));}
  let _sched_guard=celc_mir::atom::enter_scheduler_count(self.config.runtime.schedulers);
  let node=self.config.runtime.node.as_ref().map(|config|config.start().map_err(|e|error("node","E_NODE_START",format!("node {} -> {} via discovery {}: {e}",config.name,config.peer,config.discovery)))).transpose()?;
  let node_diagnostics=self.config.runtime.service_status_interval.and_then(|_|node.as_ref().zip(self.config.runtime.node.as_ref()).map(|(node,config)|crate::node_status::Source::new(node,config,"")));
  let vm=Vm::new(self.config.runtime.schedulers.max(1),4096).map_err(|e|error("runtime","E_VM",format!("{e:?}")))?;
  let config=ServiceConfig{process:self.config.runtime.process.clone(),max_actors:self.config.runtime.max_actors,await_timeout:self.config.request_timeout,
   frame:owned_async::Options{max_depth:self.config.options.max_depth,max_memory_bytes:self.config.options.max_memory_bytes,
    max_output_bytes:self.config.options.max_output_bytes,..Default::default()},..Default::default()};
  let service=Service::attach_local_with_node(&vm,config,Arc::clone(&self.catalog),self.config.runtime.mailbox_capacity,self.config.runtime.io.clone(),node)
   .map_err(|e|error("runtime","E_VM",format!("{e:?}")))?;
  let io_root=self.config.runtime.io.as_ref().map(|io|io.root.clone());
  let observer=crate::code_server::attach_with_ccm(&service,&self.config.runtime.code_path,self.config.runtime.code_root.clone(),io_root,self.config.runtime.code_modules.clone(),self.config.runtime.package_modules.clone(),self.config.runtime.package_ccm_modules.clone(),self.config.runtime.application.clone());
  observer.start_configured(self.config.runtime.observer)?;
  if self.config.runtime.service_status_interval.is_some(){service.enable_events();}
  let root=service.spawn(Arc::clone(&self.root),Arc::clone(&self.image),self.config.runtime.mailbox_capacity)
   .map_err(|e|error("runtime","E_ACTOR",format!("{e:?}")))?;
  let node_attached=!self.config.attached_node;
  let mut status=self.config.runtime.service_status_interval.map(crate::service_status::Watch::new);
  if let Some(status)=&mut status{status.emit("service_started",&service,self.status_view(),None);}
  if let(Some(status),Some(node))=(&mut status,node_diagnostics){status.attach_node(node);}
  Ok(Session{observer:Some(observer),plan:self,root,service,vm,stopped:false,closed_reason:None,node_attached,pool_mode:false,status,exposed_root:std::sync::atomic::AtomicBool::new(false)})
 }
 fn status_view(&self)->crate::service_status::View<'_>{crate::service_status::View{catalog:Some(&self.catalog),image:&self.image,native:false}}
}
pub struct Session{observer:Option<crate::observer::Registration>,plan:Plan,root:Arc<ScheduledActor>,service:Service,vm:Vm,stopped:bool,closed_reason:Option<&'static str>,node_attached:bool,pool_mode:bool,status:Option<crate::service_status::Watch>,exposed_root:std::sync::atomic::AtomicBool}
impl Session{
 pub(crate) fn attach_node_diagnostics(&mut self,source:crate::node_status::Source){if let Some(status)=&mut self.status{status.attach_node(source);}}
 pub(crate) fn report_node_diagnostics(&mut self){if let Some(status)=&mut self.status{status.emit_node();}}
 pub(crate) fn diagnostic_report(&self)->std::result::Result<String,()>{crate::service_status::encode("service_status",Duration::ZERO,&self.service,self.plan.status_view(),None)}
 pub fn poll_diagnostics(&mut self){if let Some(status)=&mut self.status{status.poll(&self.service,self.plan.status_view(),self.plan.config.runtime.process.requested());}}
 pub fn report_diagnostics(&mut self){if let Some(status)=&mut self.status{status.events(&self.service,self.plan.status_view());status.emit("service_status",&self.service,self.plan.status_view(),None);}}
 pub(crate) fn mark_shutdown_timeout(&mut self){self.closed_reason=Some("shutdown_timeout");}
 /// Typed scheduler handle for hosts driving concurrent requests/effects.
 pub fn scheduled_root(&self)->Arc<ScheduledActor>{self.exposed_root.store(true,Ordering::Relaxed);Arc::clone(&self.root)}
 pub fn actor_name(&self)->&str{self.plan.actor_name()}
 pub fn contract(&self)->&celc_actor::nested_contract::ActorTypeContract{self.plan.contract()}
 /// Attach the exact endpoint exported by the external service owner before
 /// admitting the first request. An ambiguous acknowledgement closes the VM.
 pub fn attach_node(&mut self,node:cel_distributed::rpc::Handle)->Result<()>{
  if !self.plan.config.attached_node||self.node_attached||self.is_stopped()||!self.idle(){return Err(error("node","E_NODE_CONTEXT","node attachment requires an idle, unattached session"));}
  if let Err(fault)=self.service.attach_exported_node_handle(node,Arc::clone(&self.root)){self.closed_reason=Some("node_attachment_failed");self.shutdown();return Err(error("node","E_NODE_CONTEXT",format!("{fault:?}")));}
  self.node_attached=true;Ok(())
 }
 pub fn handlers(&self)->Vec<(u32,String)>{self.plan.handlers()}
 pub fn is_stopped(&self)->bool{self.stopped||self.root.is_closed()}
 pub fn closed_reason(&self)->Option<&'static str>{self.closed_reason}
 pub fn lifecycle_stats(&self)->cel_nested_vm::scheduled_actor::LifecycleStats{self.service.maintain();self.service.lifecycle_stats()}
 pub fn exit_reason(&self)->Option<cel_nested_vm::scheduled_actor::ExitReason>{self.root.exit_reason()}
 fn idle(&self)->bool{self.service.is_idle()}
 /// Calls are deliberately serialized through &mut self. No request may
 /// reset a report or budget while older logical work is still in flight.
 pub fn request(&mut self,source:&str)->Result<Execution>{
  let request=self.plan.request(source)?;
  self.execute(request,None)
 }
 /// Trusted typed admission after wire decoding, without evaluating source.
 /// Each call still receives a fresh budget and drains all descendant work.
 pub fn request_values(&mut self,handler:u32,arguments:Vec<Value>,deadline:Instant)->Result<Execution>{
  let signature=crate::asynchronous::remote_handler_signature(self.contract(),handler)?;
  if arguments.len()!=signature.arguments.len(){return Err(error("request","E_REMOTE_SCHEMA","argument count mismatch"));}
  for (field,value) in signature.arguments.iter().zip(&arguments){field.shape.validate_value(value).map_err(|_|error("request","E_REMOTE_SCHEMA","argument type mismatch"))?;}
  self.execute(Request{handler,arguments,result:signature.output.clone()},Some(deadline))
 }
 fn execute(&mut self,request:Request,remote_deadline:Option<Instant>)->Result<Execution>{
  if self.plan.config.runtime.process.requested(){return Err(error("runtime","E_SHUTTING_DOWN","resident service is draining; new requests are rejected"));}
  if self.is_stopped(){return Err(error("request","E_ACTOR_STOPPED","resident Actor is stopped"));}
  if !self.node_attached{return Err(error("request","E_NODE_CONTEXT","attach the external node before admitting requests"));}
  let options=&self.plan.config.options;
  let cancel_set=options.cancel.as_ref().is_some_and(|flag|flag.load(Ordering::Acquire));
  let now=Instant::now();let local_deadline=now+self.plan.config.request_timeout;
  let deadline=remote_deadline.map_or(local_deadline,|at|at.min(local_deadline));
  let can_leaf_fast=!cancel_set&&deadline>now
   &&self.status.is_none()
   &&self.plan.config.runtime.service.is_none()
   &&!self.exposed_root.load(Ordering::Relaxed)
   &&self.plan.config.runtime.observer.is_none()&&self.plan.config.runtime.io.is_none();
  if can_leaf_fast{
   let leaf_options=owned_async::Options{
    deadline:Some(deadline),cancel:options.cancel.clone(),max_depth:options.max_depth,
    max_memory_bytes:options.max_memory_bytes,max_output_bytes:options.max_output_bytes,..Default::default()
   };
   match self.service.try_isolated_root_scalar_reply(&self.root,request.handler,&request.arguments,&leaf_options){
    Ok(Some((reply,stats)))=>{
     let mut outcome=crate::asynchronous::empty_outcome();
     outcome.reply=Some(reply);outcome.stats=stats;
     return Ok(Execution{outcome,result_type:request.result,checked_only:false});
    }
    Ok(None)=>{}
    Err(e)=>{
     self.closed_reason=Some("not_idle");self.shutdown();
     return Err(error("request","E_NOT_IDLE",format!("resident service could not isolate the next request: {e:?}")));
    }
   }
  }else{
   if let Err(e)=self.service.take_local_report_when_idle(){
    self.closed_reason=Some("not_idle");self.shutdown();return Err(error("request","E_NOT_IDLE",format!("resident service could not isolate the next request: {e:?}")));
   }
   if cancel_set{
    let mut outcome=crate::asynchronous::empty_outcome();outcome.error=Some(cel_nested_vm::eval::Error::Cancelled);
    return Ok(Execution{outcome,result_type:request.result,checked_only:false});
   }
   if deadline<=now{return Err(error("request","E_REMOTE_TIMEOUT","remote request expired before admission"));}
  }
  let options=self.plan.config.options.clone();
  let shared=Arc::new(owned_async::SharedBudget::new(options.max_output_bytes));
  let call_options=owned_async::Options{
   deadline:Some(deadline),cancel:None,max_depth:options.max_depth,max_memory_bytes:options.max_memory_bytes,
   max_output_bytes:options.max_output_bytes,shared:Some(Arc::clone(&shared)),..Default::default()
  };
  // These scalar reply shapes have an identity round trip through the wire
  // representation. Other replies retain the portable boundary checks.
  let call=if matches!(request.result,None|Some(ValueShape::I64|ValueShape::U64|ValueShape::Bool)){
   self.root.try_call_local_inline_with_options(request.handler,request.arguments,call_options).map(RequestCall::Scalar)
  }else{
   self.root.try_call_inline_with_options(request.handler,request.arguments,call_options).map(RequestCall::Portable)
  }.map_err(|e|error("admission","E_ADMISSION",format!("{:?}",e.fault)))?;
  let mut outcome=crate::asynchronous::empty_outcome();
  let process=self.plan.config.runtime.process.clone();let grace=self.plan.config.runtime.shutdown_grace;let mut shutdown_at=None;
  let mut control=||{
   if process.requested(){let at=*shutdown_at.get_or_insert_with(||Instant::now()+grace);if Instant::now()>=at{return Some(cel_nested_vm::eval::Error::ShutdownTimeout);}}
   if options.cancel.as_ref().is_some_and(|flag|flag.load(Ordering::Acquire)){Some(cel_nested_vm::eval::Error::Cancelled)}
   else if Instant::now()>=deadline{Some(cel_nested_vm::eval::Error::DeadlineExceeded)}else{None}
  };
  loop{
   self.poll_diagnostics();
   if let Some(error)=control(){call.cancel();outcome.error=Some(error);break;}
   match call.receive(request.result.as_ref(),deadline){
    Ok(Ok(reply))=>{outcome.reply=reply;break;},
    Ok(Err(error))=>{outcome.error=Some(error);break;},Err(RecvTimeoutError::Timeout)=>{},
    Err(RecvTimeoutError::Disconnected)=>{outcome.error=Some(cel_nested_vm::eval::Error::Cancelled);break;},
   }
  }
  while outcome.error.is_none()&&!self.idle(){
   self.poll_diagnostics();
   if let Some(error)=control(){outcome.error=Some(error);break;}
   if let Some(error)=shared.failure().or_else(||self.service.local_stats().and_then(|stats|stats.first_failure)){outcome.error=Some(error.into());break;}
   std::thread::sleep(Duration::from_millis(5));
  }
  if outcome.error.is_some(){
   if matches!(outcome.error,Some(cel_nested_vm::eval::Error::ShutdownTimeout)){self.mark_shutdown_timeout();}
   let cleanup=Instant::now()+Duration::from_secs(1);
   loop{
    self.service.cancel_request(&shared);if self.idle(){break;}
    if Instant::now()>=cleanup{self.closed_reason=Some("cleanup_failed");self.shutdown();break;}
    std::thread::sleep(Duration::from_millis(5));
   }
  }
  let root_report=call.report();self.service.collect_report(root_report.clone());
  // A terminating turn can publish lifecycle work after the first idle observation.
  // Only taking the report successfully resets it. Wait for the new work to settle.
  let completed = loop {
   match self.service.take_local_report_when_idle() {
    Err(_) if !self.stopped && Instant::now() < deadline => {
     self.poll_diagnostics();
     std::thread::sleep(Duration::from_millis(1));
    }
    result => break result,
   }
  };
  match completed {
   Ok(Some((report,stats)))=>{
    outcome.stats=report.stats;outcome.output=report.output;
    if outcome.error.is_none(){outcome.error=stats.first_failure.map(Into::into);}
   },
   _=>{outcome.stats=root_report.stats;outcome.output=root_report.output;self.closed_reason=Some("cleanup_failed");self.shutdown();if outcome.error.is_none(){outcome.error=Some(fault("resident request cleanup failed; service closed"));}},
  }
  if outcome.error.is_none(){outcome.error=shared.failure().map(Into::into);}
  if self.root.is_closed(){
   let reason=self.root.exit_reason();let abnormal=reason.as_ref().is_some_and(|reason|reason.abnormal());
   if abnormal&&(outcome.error.is_none()||matches!(outcome.error,Some(cel_nested_vm::eval::Error::Cancelled))){outcome.error=Some(fault(format!("resident Actor exited: {reason:?}")));}
   if self.closed_reason.is_none(){self.closed_reason=Some(if abnormal{"actor_failed"}else{"actor_stopped"});}
if !self.pool_mode{self.shutdown();}
  }
  self.poll_diagnostics();Ok(Execution{outcome,result_type:request.result,checked_only:false})
 }
 pub fn shutdown(&mut self){if self.stopped{return;}self.stopped=true;self.observer.take();if self.closed_reason.is_none(){self.closed_reason=Some("shutdown");}self.service.shutdown();self.vm.shutdown();if let Some(status)=&mut self.status{status.events(&self.service,self.plan.status_view());let error=(self.closed_reason==Some("shutdown_timeout")).then_some(cel_nested_vm::eval::Error::ShutdownTimeout);status.emit("service_stopped",&self.service,self.plan.status_view(),error.as_ref());}}
}
impl Drop for Session{fn drop(&mut self){self.shutdown();}}
/// One verified entry shares one VM/catalog across all its instances.
/// The host serializes requests, preserving the resident budget boundary.
pub struct Pool{session:Session,roots:std::collections::BTreeMap<u64,Arc<ScheduledActor>>,first:Option<Arc<ScheduledActor>>}
impl Plan{
 pub fn start_pool(self)->Result<Pool>{
  let mut session=self.start()?;session.pool_mode=true;let first=Some(Arc::clone(&session.root));
  Ok(Pool{session,roots:Default::default(),first})
 }
}
impl Pool{
 pub fn spawn(&mut self)->Result<u64>{
  if self.session.stopped{return Err(error("spawn","E_POOL_CLOSED","Actor entry VM is closed"));}
  let root=if let Some(first)=self.first.take(){first}else{
   self.session.service.spawn(Arc::clone(&self.session.plan.root),Arc::clone(&self.session.plan.image),self.session.plan.config.runtime.mailbox_capacity)
    .map_err(|e|error("spawn","E_ADMISSION",format!("{e:?}")))?
  };
  let id=root.id();self.roots.insert(id,root);Ok(id)
 }
 pub fn bind(&mut self,node:cel_distributed::rpc::Handle,address:cel_distributed::RemoteActor,id:u64)->Result<()>{
  let root=self.roots.get(&id).cloned().ok_or_else(||error("spawn","E_INSTANCE","unknown Actor instance"))?;
  self.attach(node)?;
  self.session.service.bind_node_export(address,root).map_err(|e|error("spawn","E_EXPORT_CONTEXT",format!("{e:?}")))
 }
 pub fn attach(&mut self,node:cel_distributed::rpc::Handle)->Result<()>{
  if !self.session.node_attached{self.session.service.attach_node_handle(node).map_err(|e|error("spawn","E_NODE_CONTEXT",format!("{e:?}")))?;self.session.node_attached=true;}Ok(())
 }
 pub fn request_values(&mut self,id:u64,handler:u32,args:Vec<Value>,deadline:Instant)->Result<Execution>{
  let root=self.roots.get(&id).cloned().ok_or_else(||error("spawn","E_INSTANCE","unknown Actor instance"))?;
  self.session.root=root;self.session.closed_reason=None;self.session.request_values(handler,args,deadline)
 }
 pub fn stop(&mut self,id:u64)->bool{
  self.retire(id).is_some()
 }
 pub fn retire(&mut self,id:u64)->Option<cel_nested_vm::scheduled_actor::ExitReason>{
  let root=self.roots.remove(&id)?;self.session.service.stop(id);self.session.service.maintain();root.exit_reason()
 }
 pub fn closed_instances(&self)->Vec<u64>{self.roots.iter().filter_map(|(id,root)|(root.is_closed()||self.session.stopped).then_some(*id)).collect()}
 pub fn contract(&self)->&celc_actor::nested_contract::ActorTypeContract{self.session.contract()}
}

#[cfg(test)]
mod inline_tests{
 use super::*;
 #[test]
 fn local_call_preserves_queued_order_and_long_or_awaiting_child_turns(){
  let source=r#"
actor Counter {
 state { total:u64=0 }
 Bump() -> state.total+=5 .
 Add(): u64 -> state.total+=1, return state.total .
 Work(count:u64): u64 ->
  i:u64=0,
  while i<count { state.total+=1, i+=1 },
  return state.total
 .
 Later(): u64 -> std::time::sleep_ms(1), state.total+=1, return state.total .
}
actor Caller {
 Run(): u64 ->
  c:ActorRef<Counter>=spawn(Counter),
  send c.Bump(),
  a:u64=call c.Add(),
  b:u64=call c.Work(1000),
  d:u64=call c.Later(),
  if a!=6 orelse b!=1006 -> return 0 end,
  return d
 .
}"#;
  let mut session=Plan::compile(source,"Caller",Config::default()).unwrap().start().unwrap();
  let result=session.request_values(1,vec![],Instant::now()+Duration::from_secs(5)).unwrap();
  assert_eq!(result.outcome.error,None);
  assert_eq!(result.outcome.reply,Some(Value::U64(1007)));
 }
 #[test]
 fn first_slice_commits_once_and_long_or_waiting_turns_resume_normally(){
  let source="actor Counter { state { total:u64=0 } Add(value:u64):u64 -> state.total+=value,return state.total . Work(value:u64):u64 -> i:u64=0,while i<value { state.total+=1,i+=1 }, return state.total . Later():u64 -> await std::time::sleep_ms(1),state.total+=1,return state.total . }";
  let mut session=Plan::compile(source,"Counter",Config::default()).unwrap().start().unwrap();
  for (handler,args,expected) in [(1,vec![Value::U64(1)],1),(2,vec![Value::U64(100)],101),(3,vec![],102),(1,vec![Value::U64(1)],103)]{
   let result=session.request_values(handler,args,Instant::now()+Duration::from_secs(5)).unwrap();
   assert_eq!(result.outcome.error,None);assert_eq!(result.outcome.reply,Some(Value::U64(expected)));
   if handler==2{assert!(result.outcome.stats.steps>64);}
  }
 }
}

#[cfg(test)]
mod pure_scalar_tests{
 use super::*;
 const SOURCE:&str="actor Counter{state{total:u64=0}Add(v:u64):u64 -> state.total+=v,return state.total.}";
 #[test]
 fn scalar_reply_matches_generic_result_fuel_and_overflow(){
  let plan=Plan::compile(SOURCE,"Counter",Config::default()).unwrap();
  let mut fast=plan.clone().start().unwrap();
  let mut slow=plan.start().unwrap();
  let _root=slow.scheduled_root();
  for v in [9,13,0]{
   let until=Instant::now()+Duration::from_secs(5);
   let a=fast.request_values(1,vec![Value::U64(v)],until).unwrap().outcome;
   let b=slow.request_values(1,vec![Value::U64(v)],until).unwrap().outcome;
   assert!(a.error.is_none()&&b.error.is_none());
   assert_eq!(a.reply,b.reply);
   assert_eq!(a.stats.backend,"actor-u64-leaf");
   assert_eq!(a.stats.fuel_used,b.stats.fuel_used);
  }
  assert_eq!(fast.root.snapshot(),slow.root.snapshot());
  let until=Instant::now()+Duration::from_secs(5);
  let a=fast.request_values(1,vec![Value::U64(u64::MAX)],until).unwrap();
  let b=slow.request_values(1,vec![Value::U64(u64::MAX)],until).unwrap();
  assert!(a.outcome.error.is_some()&&b.outcome.error.is_some());
  assert_eq!(fast.root.snapshot(),slow.root.snapshot());
 }
 #[test]
 fn scalar_reply_supports_signed_bits_branching_and_wider_state(){
  let source=r#"actor Flags {
   state { total:i64=0, active:bool=false, a:u64=1, b:u64=2, c:u64=3 }
   Change(delta:i64, flag:bool):bool ->
    if flag -> begin state.total += delta, state.active = (state.total band 1) != 0, return state.active end end,
    state.active = false, return state.total < 0
   .
  }"#;
  let plan=Plan::compile(source,"Flags",Config::default()).unwrap();
  let mut fast=plan.clone().start().unwrap();
  let mut slow=plan.start().unwrap();
  let _root=slow.scheduled_root();
  for (delta,flag,result) in [(-3,true,true),(0,false,true),(3,true,false),(0,false,false)]{
   let until=Instant::now()+Duration::from_secs(5);
   let args=vec![Value::I64(delta),Value::Bool(flag)];
   let a=fast.request_values(1,args.clone(),until).unwrap().outcome;
   let b=slow.request_values(1,args,until).unwrap().outcome;
   assert_eq!(a.error,None);
   assert_eq!(b.error,None);
   assert_eq!(a.reply,Some(Value::Bool(result)));
   assert_eq!(a.reply,b.reply);
   assert_eq!(a.stats.backend,"actor-scalar-leaf");
   assert_eq!(a.stats.fuel_used,b.stats.fuel_used);
   assert_eq!(fast.root.snapshot(),slow.root.snapshot());
  }
 }
 #[test]
 fn stateless_signed_scalar_reply_preserves_arithmetic_faults(){
  let source="actor Math { Negate(value:i64):i64 -> return -value . }";
  let plan=Plan::compile(source,"Math",Config::default()).unwrap();
  let mut fast=plan.clone().start().unwrap();
  let mut slow=plan.start().unwrap();
  let _root=slow.scheduled_root();
  let until=Instant::now()+Duration::from_secs(5);
  let a=fast.request_values(1,vec![Value::I64(-3)],until).unwrap().outcome;
  let b=slow.request_values(1,vec![Value::I64(-3)],until).unwrap().outcome;
  assert_eq!(a.error,None);
  assert_eq!(a.reply,Some(Value::I64(3)));
  assert_eq!(a.reply,b.reply);
  assert_eq!(a.stats.backend,"actor-scalar-leaf");
  assert_eq!(a.stats.fuel_used,b.stats.fuel_used);
  let fault=fast.request_values(1,vec![Value::I64(i64::MIN)],until).unwrap().outcome.error;
  assert!(fault.is_some());
  assert_eq!(fault,slow.request_values(1,vec![Value::I64(i64::MIN)],until).unwrap().outcome.error);
  assert_eq!(fast.root.snapshot(),slow.root.snapshot());
 }
 #[test]
 fn scalar_reply_checks_deadline_and_cancel_without_mutation(){
  let mut s=Plan::compile(SOURCE,"Counter",Config::default()).unwrap().start().unwrap();
  assert!(s.request_values(1,vec![Value::U64(17)],Instant::now()).is_err());
  assert_eq!(s.root.snapshot().0,0);
  let flag=Arc::new(std::sync::atomic::AtomicBool::new(true));
  let mut config=Config::default();
  config.options.cancel=Some(flag.clone());
  let mut s=Plan::compile(SOURCE,"Counter",config).unwrap().start().unwrap();
  let until=Instant::now()+Duration::from_secs(5);
  assert!(s.request_values(1,vec![Value::U64(17)],until).unwrap().outcome.error.is_some());
  assert_eq!(s.root.snapshot().0,0);
  flag.store(false,Ordering::Release);
  assert_eq!(s.request_values(1,vec![Value::U64(1)],until).unwrap().outcome.reply,Some(Value::U64(1)));
 }
}
