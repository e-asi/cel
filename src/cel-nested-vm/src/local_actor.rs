//! Local Actor operation control plane. No scheduler worker waits for another
//! mailbox or reply. References fence the service domain and Actor type;
//! monotonically allocated slots are never reused. Replies retain custody
//! through registry backpressure without repeating admission or execution.
use std::collections::{BTreeMap,HashMap,VecDeque};
use std::sync::{Arc,Weak,Mutex,mpsc::{self,Sender,SyncSender,TryRecvError}};
use std::sync::atomic::{AtomicBool,AtomicU64,AtomicUsize,Ordering};
use arc_swap::ArcSwap;
use std::thread::{self,JoinHandle};
use std::time::{Duration,Instant};
use cel_code_lifetime::CodeImage;
use celc_actor::{local_actor::{Prepared,Operation,Kind},nested_contract::decode_typed};
use celc_actor::select::is_shell_task;
use celc_mir::sum_layout::{Value,ValueShape};
use crate::{Fault,async_actor::{Plan,CallReport},scheduled_actor::{Owner,Call,LocalCall,Effect,Reply,RestartPolicy,RestartStrategy},wait_registry::WaitError};
use crate::state_migration::Migration;
use crate::wait_registry::LocalReply;
#[path="ref_actor.rs"]
mod references;
fn invalid(message:impl Into<String>)->Fault{Fault::InvalidValue(message.into())}
#[derive(Clone)]
struct Resolved{operation:Operation,arguments:Vec<ValueShape>,result:Option<ValueShape>}
#[derive(Clone)]
pub(crate) struct ActorSourceSchema{
 pub(crate) image:Arc<CodeImage>,pub(crate) program:Arc<celc_parser::Program>,pub(crate) upgrades:Vec<celc_parser::UpgradeDecl>,
}
/// High-water marks travel with the live catalog, including deleted fields.
/// They are not recovered from an independently compiled source release.
type MemberHistory=BTreeMap<String,(u32,u32)>;
pub struct Catalog{plans:BTreeMap<String,Arc<Plan>>,operations:BTreeMap<String,Resolved>,image:Arc<CodeImage>,sources:BTreeMap<String,ActorSourceSchema>,member_history:MemberHistory}
fn member_watermarks(plan:&Plan)->(u32,u32){
 let contract=plan.contract();
 (contract.state.iter().map(|field|field.id).max().unwrap_or(0),
  contract.handlers.iter().map(|handler|handler.id).max().unwrap_or(0))
}
fn merge_member_history(plans:&BTreeMap<String,Arc<Plan>>,previous:&MemberHistory,next:&MemberHistory)->MemberHistory{
 plans.iter().map(|(name,plan)|{
  let (field,handler)=member_watermarks(plan);
  let old=previous.get(name).copied().unwrap_or_default();
  let new=next.get(name).copied().unwrap_or_default();
  (name.clone(),(field.max(old.0).max(new.0),handler.max(old.1).max(new.1)))
 }).collect()
}
impl Catalog{
 pub fn align_member_ids(&self,program:&mut celc_parser::Program){
  for item in &mut program.items{
   let celc_parser::Item::Actor(actor)=item else{continue;};
   let Some(plan)=self.plans.get(&actor.name)else{continue;};
   let contract=plan.contract();
   let (field_floor,handler_floor)=self.member_history.get(&actor.name).copied().unwrap_or_default();
   actor.inherit_member_ids_with_floor(contract.state.iter().map(|field|(field.name.as_str(),field.id)),
    contract.handlers.iter().map(|handler|(handler.name.as_str(),handler.id)),field_floor,handler_floor);
  }
 }
 fn require_member_history(&self,next:&Self)->Result<(),Fault>{
  for (name,old) in &self.plans{
   let Some(new)=next.plans.get(name)else{continue;};
   let (field_floor,handler_floor)=self.member_history.get(name).copied().unwrap_or_else(||member_watermarks(old));
   let old=old.contract();let new=new.contract();
   let old_fields:HashMap<_,_>=old.state.iter().map(|field|(field.name.as_str(),field.id)).collect();
   let old_handlers:HashMap<_,_>=old.handlers.iter().map(|handler|(handler.name.as_str(),handler.id)).collect();
   for field in &new.state{
    if !old_fields.contains_key(field.name.as_str())&&field.id<=field_floor{
     return Err(invalid(format!("Actor {name} state field {} reuses a historical ID {}",field.name,field.id)));
    }
   }
   for handler in &new.handlers{
    if !old_handlers.contains_key(handler.name.as_str())&&handler.id<=handler_floor{
     return Err(invalid(format!("Actor {name} Handler {} reuses a historical ID {}",handler.name,handler.id)));
    }
   }
  }
  Ok(())
 }
 /// Retain the ID high-water marks of earlier releases after lowering the new source.
 pub fn with_member_history(mut self,previous:Option<&Self>)->Result<Self,Fault>{
  let Some(previous)=previous else{return Ok(self);};
  previous.require_member_history(&self)?;
  self.member_history=merge_member_history(&self.plans,&previous.member_history,&self.member_history);
  Ok(self)
 }
 fn merge_shell(&self,next:&Self)->Result<Self,Fault>{
  self.require_member_history(next)?;
  let mut plans=self.plans.clone();
  // The previous entry's scoped tasks are drained before publication. Only
  // user Actors and tasks attached to stored definitions carry forward.
  plans.retain(|name,_|!is_shell_task(name));
  for (name,plan) in &next.plans{
   if let Some(old)=plans.get(name){
    let prior=old.contract();let target=plan.contract();
    if prior.actor_type_id!=target.actor_type_id||prior.handlers!=target.handlers{
     return Err(invalid("Shell update changes a Handler signature; reset the session before changing its schema"));
    }
    if prior.directory_hash!=target.directory_hash&&(target.version<=prior.version||!next.sources.contains_key(name)){
     return Err(invalid("Shell state changes require a higher Actor version"));
    }
   }
   plans.insert(name.clone(),Arc::clone(plan));
  }
  let mut operations=self.operations.clone();
  operations.retain(|_,operation|!is_shell_task(&operation.operation.actor));
  for (name,operation) in &next.operations{
   if let Some(old)=operations.get(name){
    if old.arguments!=operation.arguments||old.result!=operation.result||old.operation.actor!=operation.operation.actor
     ||old.operation.handler!=operation.operation.handler||old.operation.kind!=operation.operation.kind{
     return Err(invalid("Shell reload changes an Actor operation signature"));
    }
   }
   operations.insert(name.clone(),operation.clone());
  }
  let mut sources=self.sources.clone();
  sources.retain(|name,_|!is_shell_task(name));sources.extend(next.sources.clone());
  let member_history=merge_member_history(&plans,&self.member_history,&next.member_history);
  Ok(Self{plans,operations,image:Arc::clone(&next.image),sources,member_history})
 }
 pub fn check_publication(&self,next:&Self)->Result<bool,Fault>{Ok(!self.prepare_publication(next)?.is_empty())}
 fn require_compatible_operations(&self,next:&Self)->Result<(),Fault>{
  for(name,old)in &self.operations{
   let new=next.operations.get(name).ok_or_else(||invalid("group upgrade removed an Actor operation"))?;
   if old.arguments!=new.arguments||old.result!=new.result||old.operation.actor!=new.operation.actor||old.operation.handler!=new.operation.handler||old.operation.kind!=new.operation.kind{return Err(invalid("group upgrade changed an Actor operation signature"));}
  }
  Ok(())
 }
 pub fn require_additive(&self,next:&Self)->Result<(),Fault>{
  self.require_member_history(next)?;
  self.require_compatible_operations(next)?;
  for(name,old)in &self.plans{
   let new=next.plans.get(name).ok_or_else(||invalid("group upgrade removed an Actor type"))?;
   old.contract().require_additive(new.contract()).map_err(|error|invalid(error.0))?;
  }
  Ok(())
 }
 pub(crate) fn prepare_publication(&self,next:&Self)->Result<BTreeMap<u128,Migration>,Fault>{
  self.require_member_history(next)?;
  self.require_compatible_operations(next)?;
  let mut migrations=BTreeMap::new();
  for(name,old)in &self.plans{
   let new=next.plans.get(name).ok_or_else(||invalid("group upgrade removed an Actor type"))?;
   let (old,new)=(old.contract(),new.contract());
   old.require_upgrade_handlers(new).map_err(|error|invalid(error.0))?;
   if let Some(target)=next.source_schema(name).filter(|schema|schema.upgrades.iter().any(|hook|hook.from==old.version)){
    let previous=self.source_schema(name).ok_or_else(||invalid("missing previous Actor state source"))?;
    migrations.insert(old.actor_type_id,Migration::prepare(name,old,new,previous,target)?);
   }else{
    old.require_additive(new).map_err(|error|invalid(format!("Actor {name}: {}. Define code_change({}, old) to migrate changed fields",error.0,old.version)))?;
   }
  }
  Ok(migrations)
 }
 pub(crate) fn image(&self)->Arc<CodeImage>{Arc::clone(&self.image)}
 pub(crate) fn source_schema(&self,name:&str)->Option<&ActorSourceSchema>{self.sources.get(name)}
 pub(crate) fn actor_image(&self,name:&str)->Arc<CodeImage>{self.sources.get(name).map_or_else(||self.image(),|schema|Arc::clone(&schema.image))}
 pub fn compile(source:&Prepared,image:Arc<CodeImage>)->Result<Self,Fault>{
  Self::compile_profile(source,image,false,Plan::compile_managed_checked)
 }
 pub fn compile_unmanaged(source:&Prepared,image:Arc<CodeImage>)->Result<Self,Fault>{
  Self::compile_profile(source,image,false,Plan::compile_checked)
 }
 pub fn compile_managed(source:&Prepared,image:Arc<CodeImage>)->Result<Self,Fault>{
  Self::compile_profile(source,image,false,Plan::compile_managed_checked)
 }
 pub fn compile_aligned(source:&Prepared,image:Arc<CodeImage>,previous:Option<&Self>)->Result<Self,Fault>{
  Self::compile(source,image)?.with_member_history(previous)
 }
 pub fn compile_shell(source:&Prepared,image:Arc<CodeImage>)->Result<Self,Fault>{
  Self::compile_profile(source,image,true,Plan::compile_checked)
 }
 pub fn compile_code_change_source(mut program:celc_parser::Program,previous:Option<&Self>)->Result<Self,Fault>{
  if let Some(previous)=previous{previous.align_member_ids(&mut program);}
  let prepared=celc_actor::local_actor::prepare(&program).map_err(|error|invalid(error.0))?;
  Self::compile_shell(&prepared,Arc::new(CodeImage::new(1,[0;32],1,())))?.with_member_history(previous)
 }
 pub fn check_code_change(&self,next:&Self,name:&str)->Result<(),Fault>{
  self.merge_shell(next)?;
  let previous=self.plans.get(name).zip(self.source_schema(name)).ok_or_else(||invalid("missing previous Actor state schema"))?;
  let target=next.plans.get(name).zip(next.source_schema(name)).ok_or_else(||invalid("missing target Actor state schema"))?;
  Migration::prepare(name,previous.0.contract(),target.0.contract(),previous.1,target.1)?;
  Ok(())
 }
 fn compile_profile(source:&Prepared,image:Arc<CodeImage>,shell:bool,compile_plan:fn(&celc_parser::Program,&str,u32)->Result<Plan,Fault>)->Result<Self,Fault>{
  let mut schemas=BTreeMap::new();
  let program=source.program_arc();
  for item in &program.items{match item{
   celc_parser::Item::Actor(actor) if actor.name.starts_with("__cel_shared_")=>return Err(Fault::InvalidPlan(celc_async_mir::shared::DISABLED_MESSAGE.into())),
   celc_parser::Item::Function(function) if function.name.starts_with("__cel_shared_")=>return Err(Fault::InvalidPlan(celc_async_mir::shared::DISABLED_MESSAGE.into())),
   _=>{},
  }}
  for item in &program.items{if let celc_parser::Item::Actor(actor)=item{
   let actor_image=if shell{
    let version=actor.state_version.unwrap_or(1);
    let mut release_id=[0;32];release_id[..4].copy_from_slice(&version.to_le_bytes());
    Arc::new(CodeImage::new(u64::from(version),release_id,version,()))
   }else{Arc::clone(&image)};
   schemas.insert(actor.name.clone(),ActorSourceSchema{image:actor_image,program:Arc::clone(&program),upgrades:source.code_changes(&actor.name).to_vec()});
  }}
  if let Some(first_actor)=source.actors().first(){
   celc_actor::async_actor::check_program_effects(source.program())
    .map_err(|error|Fault::InvalidPlan(format!("Actor {first_actor}: {}",error.0)))?;
  }
  let actors=source.actors();
  let compile_one=|name:&String|->Result<(String,Arc<Plan>),Fault>{
   compile_plan(source.program(),name,schemas.get(name).map_or(image.state_schema,|schema|schema.image.state_schema))
    .map(|plan|(name.clone(),Arc::new(plan)))
    .map_err(|fault|match fault{Fault::InvalidPlan(message)=>Fault::InvalidPlan(format!("Actor {name}: {message}")),other=>other})
  };
  let threads=std::thread::available_parallelism().map_or(1,|n|n.get()).min(actors.len());
  let plans=if threads>1 && actors.len()>=2{
   let next=std::sync::atomic::AtomicUsize::new(0);
   type CompileBatch=Result<Vec<(String,Arc<Plan>)>,Fault>;
   let results:Vec<CompileBatch>=std::thread::scope(|scope|{
    let handles:Vec<_>=(0..threads).map(|_|scope.spawn(||{
     let mut local=Vec::new();
     loop{
      let idx=next.fetch_add(1,std::sync::atomic::Ordering::Relaxed);
      if idx>=actors.len(){break;}
      local.push(compile_one(&actors[idx])?);
     }
     Ok(local)
    })).collect();
    handles.into_iter().map(|h|h.join().unwrap_or_else(|_|Err(invalid("actor compilation thread panicked")))).collect()
   });
   let mut map=BTreeMap::new();
   for chunk in results{for (name,plan) in chunk?{map.insert(name,plan);}}
   map
  }else{
   actors.iter().map(compile_one).collect::<Result<BTreeMap<_,_>,_>>()?
  };
  let mut operations=BTreeMap::new();
  for (name,operation) in source.operations(){
   let function=source.program().items.iter().find_map(|item|match item{
    celc_parser::Item::Function(function) if &function.name==name=>Some(function),_=>None,
   }).ok_or_else(||invalid("local Actor operation signature missing"))?;
   let shape=|ty:&celc_parser::Type|ValueShape::parse_with_defs(ty,&source.program().types).map_err(|e|invalid(e.0));
   operations.insert(name.clone(),Resolved{operation:operation.clone(),arguments:function.params.iter().map(|p|shape(&p.ty)).collect::<Result<_,_>>()?,
    result:function.output.as_ref().map(shape).transpose()?});
  }
  let member_history=plans.iter().map(|(name,plan)|(name.clone(),member_watermarks(plan))).collect();
  Ok(Self{plans,operations,image,sources:schemas,member_history})
 }
 pub fn plans(&self)->&BTreeMap<String,Arc<Plan>>{&self.plans}
 pub fn with_entry(&self,name:String,plan:Arc<Plan>)->Self{
  let mut plans=self.plans.clone();plans.insert(name,plan);
  let member_history=merge_member_history(&plans,&self.member_history,&self.member_history);
  Self{plans,operations:self.operations.clone(),image:Arc::clone(&self.image),sources:self.sources.clone(),member_history}
 }
}
#[derive(Clone,Debug)]
pub struct Stats{pub inflight:usize,pub failures:usize,pub first_failure:Option<Fault>}
fn build_direct_sends(catalog:&Catalog)->HashMap<String,(u128,u32)>{
 let mut map=HashMap::new();
 for (name,resolved) in &catalog.operations{
  if resolved.operation.kind==Kind::Send{
   if let (Some(plan),Some(handler))=(catalog.plans.get(&resolved.operation.actor),resolved.operation.handler){
    map.insert(name.clone(),(plan.contract().actor_type_id,handler));
   }
  }
 }
 map
}
struct DirectRefRoutes{
 uses_select:bool,
 requests:HashMap<String,(u128,u32)>,
 receives:HashMap<String,(u128,u32,bool)>,
 calls:HashMap<String,(u128,u32)>,
 cancel_request:Option<String>,
}
fn build_direct_refs(catalog:&Catalog)->DirectRefRoutes{
 let uses_select=catalog.plans.values().any(|plan|{
  plan.contract().handlers.iter().any(|h|{
   plan.handler_program(h.id).is_some_and(|prog|{
    prog.functions().values().any(|f|{
     f.segments().iter().any(|seg|matches!(&seg.exit,celc_async_mir::owned::SegmentExit::Await{callee,..} if callee.contains("wait_any")))
    })
   })
  })
 });
 let mut requests=HashMap::new();
 let mut receives=HashMap::new();
 let mut calls=HashMap::new();
 let mut cancel_request=None;
 for (name,resolved) in &catalog.operations{
  match resolved.operation.kind{
   Kind::Request=>{
    if let (Some(plan),Some(handler))=(catalog.plans.get(&resolved.operation.actor),resolved.operation.handler){
     requests.insert(name.clone(),(plan.contract().actor_type_id,handler));
    }
   },
   Kind::Receive|Kind::ReceiveValue=>{
    if let (Some(plan),Some(handler))=(catalog.plans.get(&resolved.operation.actor),resolved.operation.handler){
     receives.insert(name.clone(),(plan.contract().actor_type_id,handler,resolved.operation.kind==Kind::ReceiveValue));
    }
   },
   Kind::Call=>{
    if let (Some(plan),Some(handler))=(catalog.plans.get(&resolved.operation.actor),resolved.operation.handler){
     calls.insert(name.clone(),(plan.contract().actor_type_id,handler));
    }
   },
   Kind::CancelRequest=>{cancel_request=Some(name.clone());},
   _=>{},
  }
 }
 DirectRefRoutes{uses_select,requests,receives,calls,cancel_request}
}
struct DirectSpawnEntry{
 plan:Arc<Plan>,
 image:Arc<CodeImage>,
 result_shape:Option<ValueShape>,
}
struct DirectLifecycleRoutes{
 epoch:u64,
 mailbox:usize,
 spawns:HashMap<String,DirectSpawnEntry>,
 stops:HashMap<String,u128>,
 self_refs:HashMap<String,u128>,
 controlling_processes:HashMap<String,u128>,
}
fn build_direct_lifecycle(catalog:&Catalog,epoch:u64,mailbox:usize)->DirectLifecycleRoutes{
 let mut spawns=HashMap::new();
 let mut stops=HashMap::new();
 let mut self_refs=HashMap::new();
 let mut controlling_processes=HashMap::new();
 for (name,resolved) in &catalog.operations{
  let Some(plan)=catalog.plans.get(&resolved.operation.actor) else{continue;};
  match resolved.operation.kind{
   Kind::Spawn=>{
    spawns.insert(name.clone(),DirectSpawnEntry{
     plan:Arc::clone(plan),
     image:catalog.actor_image(&resolved.operation.actor),
     result_shape:resolved.result.clone(),
    });
   }
   Kind::Stop=>{
    stops.insert(name.clone(),plan.contract().actor_type_id);
   }
   Kind::SelfRef=>{
    self_refs.insert(name.clone(),plan.contract().actor_type_id);
   }
   Kind::ControllingProcess=>{
    controlling_processes.insert(name.clone(),plan.contract().actor_type_id);
   }
   _=>{}
  }
 }
 DirectLifecycleRoutes{epoch,mailbox,spawns,stops,self_refs,controlling_processes}
}
struct Shared{sender:Mutex<Option<Sender<Command>>>,closed:AtomicBool,inflight:AtomicUsize,wake_pending:AtomicBool,
 business:AtomicUsize,failures:AtomicUsize,report_dirty:AtomicBool,first_failure:Mutex<Option<Fault>>,report:Mutex<CallReport>,report_limit:AtomicUsize,catalog:Mutex<Arc<Catalog>>,mailbox:usize,catalog_epoch:AtomicU64,direct_sends:ArcSwap<HashMap<String,(u128,u32)>>,direct_refs:ArcSwap<DirectRefRoutes>,direct_lifecycle:ArcSwap<DirectLifecycleRoutes>}
struct Lease{shared:Arc<Shared>,business:AtomicBool}
impl Drop for Lease{fn drop(&mut self){if self.business.load(Ordering::Acquire){self.shared.business.fetch_sub(1,Ordering::AcqRel);}self.shared.inflight.fetch_sub(1,Ordering::AcqRel);}}
#[derive(Clone)]
struct Permit{_lease:Arc<Lease>}
impl Permit{fn control(&self){if self._lease.business.swap(false,Ordering::AcqRel){self._lease.shared.business.fetch_sub(1,Ordering::AcqRel);}}}
struct Job{caller:u64,effect:Effect,permit:Permit}
struct ShellInstall{
 next:Arc<Catalog>,limit:usize,deadline:Instant,cancel:Option<Arc<AtomicBool>>,reply:SyncSender<Result<(),Fault>>,
}
pub(crate) struct ShellPublication{
 pub(crate) expected:Arc<Catalog>,pub(crate) next:Arc<Catalog>,pub(crate) merged:Arc<Catalog>,pub(crate) limit:usize,
 pub(crate) deadline:Instant,pub(crate) cancel:Option<Arc<AtomicBool>>,pub(crate) migrations:BTreeMap<u128,Migration>,
}
impl ShellPublication{
 fn prepare(handle:&Handle,install:&ShellInstall)->Result<Self,Fault>{
  let expected=Arc::clone(&handle.catalog_lock());
  let merged=Arc::new(expected.merge_shell(&install.next)?);
  let mut update=Self{expected,next:Arc::clone(&install.next),merged,limit:install.limit,deadline:install.deadline,
   cancel:install.cancel.clone(),migrations:BTreeMap::new()};
  update.check_deadline()?;
  for(name,plan)in update.next.plans().iter().filter(|(name,_)|!is_shell_task(name)){
   if let Some(previous)=update.expected.plans().get(name){
   if previous.contract().directory_hash!=plan.contract().directory_hash{
    let old=update.expected.source_schema(name).ok_or_else(||invalid("missing previous Shell schema"))?;
    let schema=update.next.source_schema(name).ok_or_else(||invalid("missing target Shell schema"))?;
    let migration=Migration::prepare(name,previous.contract(),plan.contract(),old,schema)?;
    update.migrations.insert(plan.contract().actor_type_id,migration);
    update.check_deadline()?;
   }
  }}
  Ok(update)
 }
 pub(crate) fn check_deadline(&self)->Result<(),Fault>{
  if self.cancel.as_ref().is_some_and(|cancel|cancel.load(Ordering::Acquire)){return Err(Fault::Cancelled);}
  if Instant::now()>=self.deadline{return Err(Fault::DeadlineExceeded);}
  Ok(())
 }
}
#[expect(clippy::large_enum_variant)] // One bounded command queue transfers effects without per-job boxes.
enum Command{Job(Job),Wake,AttachNode(cel_distributed::rpc::Handle,Option<Arc<crate::scheduled_actor::ScheduledActor>>,SyncSender<Result<(),Fault>>),BindExport(cel_distributed::RemoteActor,Arc<crate::scheduled_actor::ScheduledActor>,SyncSender<Result<(),Fault>>),InstallShellCatalog(ShellInstall)}
#[derive(Clone)]
pub(crate) struct Handle{shared:Arc<Shared>}
impl Handle{
 pub(crate) fn install_shell_catalog(&self,next:Arc<Catalog>,limit:usize,deadline:Instant,cancel:Option<Arc<AtomicBool>>)->Result<(),Fault>{
  let (sender,receiver)=mpsc::sync_channel(1);
  crate::lock(&self.shared.sender).as_ref().ok_or(Fault::Cancelled)?
   .send(Command::InstallShellCatalog(ShellInstall{next,limit,deadline,cancel,reply:sender})).map_err(|_|invalid("Shell Actor control queue is closed"))?;
  let wait=deadline.saturating_duration_since(Instant::now()).saturating_add(Duration::from_secs(1));
  match receiver.recv_timeout(wait){
   Ok(result)=>result,
   Err(mpsc::RecvTimeoutError::Timeout)=>Err(Fault::DeadlineExceeded),
   Err(mpsc::RecvTimeoutError::Disconnected)=>Err(Fault::Cancelled),
  }
 }
 pub(crate) fn publish_shell_catalog(&self,update:&ShellPublication,apply:impl FnOnce()->Result<(),Fault>)->Result<(),Fault>{
  let mut current=self.catalog_lock();
  if !Arc::ptr_eq(&current,&update.expected){return Err(invalid("Shell Actor catalog changed during the queued update"));}
  apply()?;
  self.refresh_direct_routes(&update.merged);
  *current=Arc::clone(&update.merged);
  self.shared.report_limit.store(update.limit,Ordering::Release);
  Ok(())
 }
 pub(crate) fn take_shell_report(&self)->CallReport{std::mem::take(&mut *crate::lock(&self.shared.report))}
 pub(crate) fn publication_idle(&self)->bool{!self.shared.closed.load(Ordering::Acquire)&&self.shared.business.load(Ordering::Acquire)==0}
 pub(crate) fn catalog_lock(&self)->std::sync::MutexGuard<'_,Arc<Catalog>>{crate::lock(&self.shared.catalog)}
 /// Resolve a local fire-and-forget `send` operation for the lock-free direct
 /// fast path without contending on `Mutex<Arc<Catalog>>`.
 pub(crate) fn is_closed(&self)->bool{self.shared.closed.load(Ordering::Acquire)}
 pub(crate) fn catalog_epoch(&self)->u64{self.shared.catalog_epoch.load(Ordering::Acquire)}
 pub(crate) fn resolve_direct_send(&self,callee:&str)->Option<(u128,u32)>{
  self.shared.direct_sends.load().get(callee).copied()
 }
 #[allow(clippy::type_complexity)]
 pub(crate) fn resolve_direct_spawn(&self,callee:&str)->Option<(u64,usize,Arc<Plan>,Arc<CodeImage>,Option<ValueShape>)>{
  let routes=self.shared.direct_lifecycle.load();
  let entry=routes.spawns.get(callee)?;
  Some((routes.epoch,routes.mailbox,Arc::clone(&entry.plan),Arc::clone(&entry.image),entry.result_shape.clone()))
 }
 pub(crate) fn resolve_direct_stop(&self,callee:&str)->Option<u128>{
  self.shared.direct_lifecycle.load().stops.get(callee).copied()
 }
 pub(crate) fn resolve_direct_self_ref(&self,callee:&str)->Option<u128>{
  self.shared.direct_lifecycle.load().self_refs.get(callee).copied()
 }
 pub(crate) fn resolve_direct_controlling_process(&self,callee:&str)->Option<u128>{
  self.shared.direct_lifecycle.load().controlling_processes.get(callee).copied()
 }
 pub(crate) fn resolve_direct_request(&self,callee:&str)->Option<(u128,u32)>{
  let routes=self.shared.direct_refs.load();
  if routes.uses_select{return None;}
  routes.requests.get(callee).copied()
 }
 pub(crate) fn resolve_direct_call(&self,callee:&str)->Option<(u128,u32)>{
  let routes=self.shared.direct_refs.load();
  routes.calls.get(callee).copied()
 }
 pub(crate) fn resolve_direct_receive(&self,callee:&str)->Option<(u128,u32,bool)>{
  let routes=self.shared.direct_refs.load();
  if routes.uses_select{return None;}
  routes.receives.get(callee).copied()
 }
 pub(crate) fn is_direct_cancel_request(&self,callee:&str)->bool{
  let routes=self.shared.direct_refs.load();
  !routes.uses_select&&routes.cancel_request.as_deref()==Some(callee)
 }
 pub(crate) fn quiescent(&self)->bool{!self.shared.closed.load(Ordering::Acquire)&&self.shared.inflight.load(Ordering::Acquire)==0}
 pub(crate) fn with_catalog_update<T>(&self,expected:&Arc<Catalog>,next:Arc<Catalog>,apply:impl FnOnce()->Result<T,Fault>)->Result<T,Fault>{
  let mut current=crate::lock(&self.shared.catalog);
  if self.shared.closed.load(Ordering::Acquire)||self.shared.inflight.load(Ordering::Acquire)!=0||!Arc::ptr_eq(&current,expected){return Err(invalid("Actor catalog changed or still has inflight work"));}
  let result=apply()?;
  self.refresh_direct_routes(&next);
  *current=next;Ok(result)
 }
 /// Called only while publishing a catalog under the Actor execution and
 /// catalog fences. All publication mechanisms must update these indexes.
 pub(crate) fn refresh_direct_routes(&self,next:&Catalog){
  let epoch=self.shared.catalog_epoch.fetch_add(1,Ordering::AcqRel).wrapping_add(1);
  let sends=build_direct_sends(next);
  let refs=build_direct_refs(next);
  let lifecycle=build_direct_lifecycle(next,epoch,self.shared.mailbox);
  self.shared.direct_sends.store(Arc::new(sends));
  self.shared.direct_refs.store(Arc::new(refs));
  self.shared.direct_lifecycle.store(Arc::new(lifecycle));
 }
 #[allow(clippy::result_large_err)] // Return the original one-shot effect without allocating on backpressure.
 pub(crate) fn try_submit(&self,caller:u64,effect:Effect)->Result<(),(Fault,Effect)>{
  self.shared.inflight.fetch_add(1,Ordering::AcqRel);
  self.shared.business.fetch_add(1,Ordering::AcqRel);
  let permit=Permit{_lease:Arc::new(Lease{shared:Arc::clone(&self.shared),business:AtomicBool::new(true)})};
  let name=&effect.request().callee;
  if effect.execution_options().shared.is_some_and(|budget|budget.is_control())&&(name.rsplit_once("_receive_").is_some_and(|(_,id)|id.parse::<u32>().is_ok())||name.ends_with("_wait_any_0")||name.ends_with("_wait_any_or_shutdown_0")){permit.control();}
  let job=Job{caller,effect,permit};
  let result={let sender=crate::lock(&self.shared.sender);match sender.as_ref(){Some(sender)=>sender.send(Command::Job(job)),None=>Err(mpsc::SendError(Command::Job(job)))}};
  match result{Ok(())=>Ok(()),Err(mpsc::SendError(Command::Job(job)))=>{
   let Job{effect,permit,..}=job;drop(permit);Err((invalid("local Actor driver closed"),effect))
  },Err(_)=>unreachable!("submitted a Job command")}
 }
 pub(crate) fn wake_if_inflight(&self){
  self.wake();
 }
 fn wake(&self){
  if self.shared.wake_pending.swap(true,Ordering::AcqRel){return;}
  let sent=crate::lock(&self.shared.sender).as_ref().is_some_and(|sender|sender.send(Command::Wake).is_ok());
  if !sent{self.shared.wake_pending.store(false,Ordering::Release);}
 }
 pub(crate) fn attach_node(&self,node:cel_distributed::rpc::Handle,root:Option<Arc<crate::scheduled_actor::ScheduledActor>>)->Result<(),Fault>{
  let (sender,receiver)=mpsc::sync_channel(1);
  {
   let queue=crate::lock(&self.shared.sender);
   let queue=queue.as_ref().ok_or_else(||invalid("local Actor driver is closed"))?;
   queue.send(Command::AttachNode(node,root,sender)).map_err(|_|invalid("node attachment control queue is closed"))?;
  }
  receiver.recv_timeout(Duration::from_secs(1)).map_err(|_|invalid("node attachment was not acknowledged"))?
 }
 pub(crate) fn bind_export(&self,address:cel_distributed::RemoteActor,root:Arc<crate::scheduled_actor::ScheduledActor>)->Result<(),Fault>{
  let(sender,receiver)=mpsc::sync_channel(1);
  crate::lock(&self.shared.sender).as_ref().ok_or_else(||invalid("local Actor driver is closed"))?
   .send(Command::BindExport(address,root,sender)).map_err(|_|invalid("export binding queue is closed"))?;
  receiver.recv_timeout(Duration::from_secs(1)).map_err(|_|invalid("export binding was not acknowledged"))?
 }
 fn bind_node_handle(&self,node:cel_distributed::rpc::Handle)->cel_distributed::rpc::Handle{
  let weak=Arc::downgrade(&self.shared);
  node.with_completion_waker(Arc::new(move||{if let Some(shared)=weak.upgrade(){Handle{shared}.wake();}}))
 }
 pub(crate) fn inflight(&self)->usize{self.shared.inflight.load(Ordering::Acquire)}
 pub(crate) fn stats(&self)->Stats{Stats{inflight:self.inflight(),failures:self.shared.failures.load(Ordering::Acquire),first_failure:crate::lock(&self.shared.first_failure).clone()}}
 fn append_output(&self,aggregate:&mut CallReport,output:&[u8]){
  let room=self.shared.report_limit.load(Ordering::Acquire).saturating_sub(aggregate.output.len());
  let end=if output.len()<=room{output.len()}else{
   let mut end=room;while end>0&&output[end]&0xc0==0x80{end-=1;}end
  };
  aggregate.output.extend_from_slice(&output[..end]);
 }
 pub(crate) fn collect_output(&self,output:&[u8]){
  if !output.is_empty(){
   self.append_output(&mut crate::lock(&self.shared.report),output);
   self.shared.report_dirty.store(true,Ordering::Release);
  }
 }
 pub(crate) fn collect(&self,report:CallReport){
  let mut aggregate=crate::lock(&self.shared.report);
  self.append_output(&mut aggregate,&report.output);
  aggregate.stats.merge(&report.stats);
  self.shared.report_dirty.store(true,Ordering::Release);
 }
 pub(crate) fn collect_stats(&self,stats:crate::eval::Stats){
  crate::lock(&self.shared.report).stats.merge(&stats);
  self.shared.report_dirty.store(true,Ordering::Release);
 }
 pub(crate) fn report(&self)->CallReport{crate::lock(&self.shared.report).clone()}
 pub(crate) fn take_report_when_idle(&self)->Result<(CallReport,Stats),Fault>{
  if self.inflight()!=0{return Err(invalid("local Actor driver still has pending work"));}
  if !self.shared.report_dirty.load(Ordering::Acquire)&&self.shared.failures.load(Ordering::Acquire)==0{
   return Ok((CallReport::default(),Stats{inflight:0,failures:0,first_failure:None}));
  }
  let report=std::mem::take(&mut *crate::lock(&self.shared.report));
  let mut first_failure=crate::lock(&self.shared.first_failure);
  let failures=self.shared.failures.swap(0,Ordering::AcqRel);
  self.shared.report_dirty.store(false,Ordering::Release);
  Ok((report,Stats{inflight:0,failures,first_failure:first_failure.take()}))
 }
 fn failure(&self,fault:Fault){
  self.shared.failures.fetch_add(1,Ordering::AcqRel);let mut first=crate::lock(&self.shared.first_failure);if first.is_none(){*first=Some(fault);}
 }
 fn close(&self){self.shared.closed.store(true,Ordering::Release);crate::lock(&self.shared.sender).take();}
}
pub(crate) struct Driver{handle:Handle,thread:Option<JoinHandle<()>>}
impl Driver{
 pub(crate) fn start(owner:Weak<Owner>,catalog:Arc<Catalog>,mailbox:usize,node:Option<cel_distributed::rpc_node::Node>)->std::io::Result<Self>{
  let (sender,receiver)=mpsc::channel();
  let direct_sends=ArcSwap::from_pointee(build_direct_sends(&catalog));
  let direct_refs=ArcSwap::from_pointee(build_direct_refs(&catalog));
  let direct_lifecycle=ArcSwap::from_pointee(build_direct_lifecycle(&catalog,0,mailbox));
  let handle=Handle{shared:Arc::new(Shared{sender:Mutex::new(Some(sender)),closed:AtomicBool::new(false),inflight:AtomicUsize::new(0),wake_pending:AtomicBool::new(false),
   business:AtomicUsize::new(0),failures:AtomicUsize::new(0),report_dirty:AtomicBool::new(false),first_failure:Mutex::new(None),report:Mutex::new(CallReport::default()),report_limit:AtomicUsize::new(usize::MAX),catalog:Mutex::new(catalog),mailbox,catalog_epoch:AtomicU64::new(0),direct_sends,direct_refs,direct_lifecycle})};
  let worker=handle.clone();let thread=thread::Builder::new().name("cel-local-actors".into()).spawn(move||run(owner,mailbox,worker,receiver,node))?;
  Ok(Self{handle,thread:Some(thread)})
 }
 pub(crate) fn handle(&self)->Handle{self.handle.clone()}
}
impl Drop for Driver{
 fn drop(&mut self){
  self.handle.close();
  if let Some(thread)=self.thread.take(){if thread.thread().id()!=thread::current().id(){let _=thread.join();}}
 }
}
struct Pending{caller:u64,call:Call,effect:Option<Effect>,shape:Option<ValueShape>,permit:Permit}
struct DownWait{caller:u64,monitor:u64,actor_type:u128,effect:Effect,permit:Permit}
struct ExitWait{caller:u64,effect:Effect,permit:Permit}
struct ChildWait{caller:u64,child:u64,actor_type:u128,effect:Effect,permit:Permit,at:Instant,restart:bool}
struct ScheduledSend{caller:u64,slot:u64,actor_type:u128,handler:u32,arguments:Vec<Value>,shape:Option<ValueShape>,options:crate::owned_async::Options}
struct ActorTimers{entries:BTreeMap<(Instant,u64),ScheduledSend>,index:HashMap<u64,Instant>,next_id:u64}
impl ActorTimers{
 fn new()->Self{Self{entries:BTreeMap::new(),index:HashMap::new(),next_id:1}}
 fn schedule(&mut self,delay_ms:u64,item:ScheduledSend)->Result<u64,Fault>{
  let at=Instant::now().checked_add(Duration::from_millis(delay_ms)).ok_or_else(||invalid("send_after deadline overflow"))?;
  let id=self.next_id;
  self.next_id=self.next_id.checked_add(1).ok_or_else(||invalid("actor timer id exhausted"))?;
  self.index.insert(id,at);
  self.entries.insert((at,id),item);
  Ok(id)
 }
 fn cancel(&mut self,id:u64)->bool{
  let Some(at)=self.index.remove(&id) else{return false;};
  self.entries.remove(&(at,id)).is_some()
 }
 fn next_wait(&self)->Duration{
  let max_wait=Duration::from_millis(5);
  let Some(&(at,_))=self.entries.keys().next() else{return max_wait;};
  at.saturating_duration_since(Instant::now()).min(max_wait)
 }
 fn sweep(&mut self,owner:&Owner,pending:&mut VecDeque<Pending>,handle:&Handle){
  let now=Instant::now();
  while let Some(&(at,id))=self.entries.keys().next(){
   if at>now{break;}
   let item=self.entries.remove(&(at,id)).unwrap();
   self.index.remove(&id);
   if let Ok(call)=owner.admit(item.slot,item.actor_type,item.handler,item.arguments,item.options){
    handle.shared.inflight.fetch_add(1,Ordering::AcqRel);
    let permit=Permit{_lease:Arc::new(Lease{shared:Arc::clone(&handle.shared),business:AtomicBool::new(false)})};
    pending.push_back(Pending{caller:item.caller,call,effect:None,shape:item.shape,permit});
   }
  }
 }
}
#[derive(Clone,Copy)]
enum Receipt{Down{observer:u64,monitor:u64,actor_type:u128},Exit{observer:u64,serial:u64}}
struct EventReceipt{owner:Weak<Owner>,item:Receipt,committed:bool}
impl EventReceipt{
 fn commit(mut self){if let Some(owner)=self.owner.upgrade(){match self.item{
  Receipt::Down{observer,monitor,actor_type}=>owner.complete_down(observer,monitor,actor_type),Receipt::Exit{observer,serial}=>owner.complete_exit(observer,serial),
 }}self.committed=true;}
}
impl Drop for EventReceipt{fn drop(&mut self){if !self.committed{if let Some(owner)=self.owner.upgrade(){match self.item{
 Receipt::Down{observer,monitor,actor_type}=>owner.release_down(observer,monitor,actor_type),Receipt::Exit{observer,..}=>owner.release_exit(observer),
}}}}}
struct Ready{reply:Option<Reply>,_permit:Permit,receipt:Option<EventReceipt>,reference:Option<cel_mailbox::ReceiveClaim<references::Message,cel_mailbox::Reference>>,start:Option<references::StartReceipt>,watch:Option<references::WatchReceipt>,link_exit:Option<references::LinkReceipt>}
impl Drop for Ready{fn drop(&mut self){if let Some(reply)=&self.reply{reply.cancel_wait();}}}
impl Ready{
 fn deliver(mut self,handle:&Handle)->Option<Self>{
  let reply=self.reply.take().unwrap();
  match reply.try_deliver(){
   Ok(_)=>{
    if let Some(receipt)=self.receipt.take(){receipt.commit();}
    if let Some(receipt)=self.reference.take(){drop(receipt.commit());}
    if let Some(receipt)=self.start.take(){receipt.commit();handle.wake();}
    if let Some(receipt)=self.watch.take(){receipt.commit();handle.wake();}
    if let Some(receipt)=self.link_exit.take(){receipt.commit();}
    None
   },
   Err((WaitError::BufferFull,reply))=>{self.reply=Some(reply);Some(self)},
   Err(_)=>None,
  }
 }
}
fn result(effect:Effect,reply:Option<Value>,permit:Permit,ready:&mut VecDeque<Ready>){
 match effect.encode_result(reply){Ok(reply)=>queue_reply(reply,permit,ready),Err((fault,effect,_))=>effect.fail(fault)}
}
fn queue_reply(reply:Reply,permit:Permit,ready:&mut VecDeque<Ready>){
 ready.push_back(Ready{reply:Some(reply),_permit:permit,receipt:None,reference:None,start:None,watch:None,link_exit:None});
}
fn cycle(edges:&HashMap<u64,u64>,caller:u64,target:u64)->bool{
 let mut cursor=target;
 for _ in 0..=edges.len(){if cursor==caller{return true;}let Some(next)=edges.get(&cursor) else{return false;};cursor= *next;}
 true
}
fn sweep(pending:&mut VecDeque<Pending>,edges:&mut HashMap<u64,u64>,ready:&mut VecDeque<Ready>,handle:&Handle){
 // Sweep the entries already present once and reuse the queue on wake.
 for _ in 0..pending.len(){
  let entry=pending.pop_front().unwrap();
  if let Some(entry)=finish_pending(entry,edges,ready,handle){pending.push_back(entry);}
 }
}
fn finish_pending(mut entry:Pending,edges:&mut HashMap<u64,u64>,ready:&mut VecDeque<Ready>,handle:&Handle)->Option<Pending>{
 if entry.effect.as_ref().is_some_and(|effect|!effect.is_pending()){
  entry.call.cancel();handle.collect(entry.call.report());edges.remove(&entry.caller);return None;
 }
 let received=match entry.call.receiver().try_recv(){
  Ok(reply)=>reply,Err(TryRecvError::Empty)=>return Some(entry),
  Err(TryRecvError::Disconnected)=>Err(Fault::Cancelled),
 };
 handle.collect(entry.call.report());
 entry.call.finish_scope();
 if entry.effect.is_some(){edges.remove(&entry.caller);}
 match received{
  Ok(wire)=>if let Some(effect)=entry.effect.take(){
   if let Some(reply)=LocalReply::from_wire(&wire,entry.shape.as_ref()){
    match effect.scalar_result(reply){Ok(reply)=>queue_reply(reply,entry.permit,ready),Err((fault,effect))=>effect.fail(fault)}
   }else{
    let reply=entry.shape.as_ref().map(|shape|decode_typed(shape,&wire).map_err(|e|invalid(e.0))).transpose();
    match reply{Ok(reply)=>result(effect,reply,entry.permit,ready),Err(fault)=>{handle.failure(fault.clone());effect.fail(fault);}}
   }
  },
  Err(fault)=>{
   if !entry.call.failure_isolated(){handle.failure(fault.clone());}
   if let Some(effect)=entry.effect.take(){effect.fail(fault);}
  }
 }
 None
}
fn sweep_down(owner:&Owner,weak:&Weak<Owner>,waiting:&mut Vec<DownWait>,edges:&mut HashMap<u64,u64>,ready:&mut VecDeque<Ready>){
 if waiting.is_empty(){return;}
 let mut keep=Vec::new();
 for entry in waiting.drain(..){
  if !entry.effect.is_pending(){owner.release_down(entry.caller,entry.monitor,entry.actor_type);edges.remove(&entry.caller);continue;}
  match owner.poll_down(entry.caller,entry.monitor,entry.actor_type){
   Ok(Some(reason))=>{
    edges.remove(&entry.caller);
    let receipt=EventReceipt{owner:weak.clone(),item:Receipt::Down{observer:entry.caller,monitor:entry.monitor,actor_type:entry.actor_type},committed:false};
    match entry.effect.encode_result(Some(reason.value())){
     Ok(reply)=>ready.push_back(Ready{reply:Some(reply),_permit:entry.permit,receipt:Some(receipt),reference:None,start:None,watch:None,link_exit:None}),Err((fault,effect,_))=>effect.fail(fault),
    }
   },
   Ok(None)=>keep.push(entry),Err(fault)=>{edges.remove(&entry.caller);entry.effect.fail(fault);},
  }
 }
 *waiting=keep;
}
fn sweep_exit(owner:&Owner,weak:&Weak<Owner>,waiting:&mut Vec<ExitWait>,ready:&mut VecDeque<Ready>){
 if waiting.is_empty(){return;}
 let mut keep=Vec::new();for entry in waiting.drain(..){
  if !entry.effect.is_pending(){owner.release_exit(entry.caller);continue;}
  match owner.poll_exit(entry.caller){
   Ok(Some(signal))=>{
    let receipt=EventReceipt{owner:weak.clone(),item:Receipt::Exit{observer:entry.caller,serial:signal.serial},committed:false};
    match entry.effect.encode_result(Some(signal.value())){
     Ok(reply)=>ready.push_back(Ready{reply:Some(reply),_permit:entry.permit,receipt:Some(receipt),reference:None,start:None,watch:None,link_exit:None}),Err((fault,effect,_))=>effect.fail(fault),
    }
   },Ok(None)=>keep.push(entry),Err(fault)=>{owner.release_exit(entry.caller);entry.effect.fail(fault);},
  }
 }*waiting=keep;
}
#[allow(clippy::result_large_err)] // Return the original linear capability on rejection.
fn sweep_children(owner:&Owner,waiting:&mut Vec<ChildWait>,ready:&mut VecDeque<Ready>){
 if waiting.is_empty(){return;}
 let mut keep=Vec::new();for entry in waiting.drain(..){
  if !entry.effect.is_pending(){continue;}
  match owner.poll_child_ready(entry.caller,entry.child,entry.actor_type){
   Ok(Ok(Some(id)))=>{let value=Value::Record(vec![Value::U64(owner.domain()),Value::U64(id)]);
    let value=if entry.restart{value}else{Value::Ok(Box::new(Value::Some(Box::new(value))))};result(entry.effect,Some(value),entry.permit,ready);
   },
   Ok(Err(message))=>if entry.restart{entry.effect.fail(invalid(message));}else{result(entry.effect,Some(Value::Err(Box::new(Value::Text(message)))),entry.permit,ready);},
   Ok(Ok(None)) if Instant::now()>=entry.at=>if entry.restart{entry.effect.fail(Fault::DeadlineExceeded);}else{result(entry.effect,Some(Value::Ok(Box::new(Value::None))),entry.permit,ready);},
   Ok(Ok(None))=>keep.push(entry),Err(fault)=>entry.effect.fail(fault),
  }
 }*waiting=keep;
}
#[expect(clippy::result_large_err)] // Rejection returns the original one-shot effect to its owner.
fn route(owner:&Owner,handle:&Handle,catalog:&Catalog,mailbox:usize,mut job:Job,pending:&mut VecDeque<Pending>,waiting:&mut Vec<DownWait>,signals:&mut Vec<ExitWait>,children:&mut Vec<ChildWait>,edges:&mut HashMap<u64,u64>,ready:&mut VecDeque<Ready>,references:&mut references::State,timers:&mut ActorTimers)->Result<(),(Fault,Effect)>{
 let operation=match catalog.operations.get(&job.effect.request().callee){Some(operation)=>operation,None=>return Err((invalid("unknown local Actor operation"),job.effect))};
 if operation.result.as_ref()!=job.effect.request().result_shape.as_deref()||operation.arguments.len()!=job.effect.request().arguments.len(){return Err((invalid("local Actor operation signature mismatch"),job.effect));}
 for (shape,value) in operation.arguments.iter().zip(&job.effect.request().arguments){if let Err(error)=shape.validate_value(value){return Err((invalid(error.0),job.effect));}}
 if !job.effect.begin_submission(){return Ok(());}
 let operation=&operation.operation;
 if operation.kind==Kind::CancelTimer{
  let [Value::U64(timer_id)]=job.effect.request().arguments.as_slice() else{return Err((invalid("cancel_timer expects timer_id: u64"),job.effect));};
  let cancelled=timers.cancel(*timer_id);
  result(job.effect,Some(Value::Bool(cancelled)),job.permit,ready);
  return Ok(());
 }
 if celc_actor::local_actor::is_remote_operation(operation.kind)||matches!(operation.kind,Kind::MakeRef|Kind::RefEqual|Kind::Request|Kind::TryRequest|Kind::Receive|Kind::ReceiveValue|Kind::WaitAny|Kind::WaitAnyShutdown|Kind::CancelRequest|Kind::Post){return references.route(owner,catalog,job,operation,ready);}
 let plan=&catalog.plans[&operation.actor];
 if operation.kind==Kind::SupervisionDrain{
  if let Err(fault)=owner.validate_actor(job.caller,plan.contract().actor_type_id){return Err((fault,job.effect));}
  return match owner.drain_supervision(job.caller){Ok(changed)=>{result(job.effect,Some(Value::Bool(changed)),job.permit,ready);Ok(())},Err(fault)=>Err((fault,job.effect))};
 }
 if operation.kind==Kind::SupervisionBackoff{
  if let Err(fault)=owner.validate_actor(job.caller,plan.contract().actor_type_id){return Err((fault,job.effect));}
  let [Value::U64(initial),Value::U64(max),Value::U64(jitter),Value::U64(reset)]=job.effect.request().arguments.as_slice() else{return Err((invalid("invalid backoff arguments"),job.effect));};
  if let Err(fault)=owner.configure_backoff(job.caller,*initial,*max,*jitter,*reset){return Err((fault,job.effect));}
  result(job.effect,None,job.permit,ready);return Ok(());
 }
 if operation.kind==Kind::SupervisionInfo{
  if let Err(fault)=owner.validate_actor(job.caller,plan.contract().actor_type_id){return Err((fault,job.effect));}
  return match owner.supervision_info(job.caller){Ok(info)=>{result(job.effect,Some(info),job.permit,ready);Ok(())},Err(fault)=>Err((fault,job.effect))};
 }
 if operation.kind==Kind::StopChildren{
  if let Err(fault)=owner.validate_actor(job.caller,plan.contract().actor_type_id){return Err((fault,job.effect));}
  return match owner.stop_children(job.caller){Ok(count)=>{result(job.effect,Some(Value::U64(count)),job.permit,ready);Ok(())},Err(fault)=>Err((fault,job.effect))};
 }
 if operation.kind==Kind::Supervision{
  if let Err(fault)=owner.validate_actor(job.caller,plan.contract().actor_type_id){return Err((fault,job.effect));}
  let [Value::Text(strategy),Value::U64(limit),Value::U64(window)]=job.effect.request().arguments.as_slice() else{return Err((invalid("invalid supervision group arguments"),job.effect));};
  let strategy=match RestartStrategy::parse(strategy){Ok(strategy)=>strategy,Err(fault)=>return Err((fault,job.effect))};
  if let Err(fault)=owner.configure_supervision(job.caller,strategy,*limit,*window){return Err((fault,job.effect));}
  result(job.effect,None,job.permit,ready);return Ok(());
 }
 if operation.kind==Kind::SelfRef{
  if let Err(fault)=owner.validate_actor(job.caller,plan.contract().actor_type_id){return Err((fault,job.effect));}
  result(job.effect,Some(Value::Record(vec![Value::U64(owner.domain()),Value::U64(job.caller)])),job.permit,ready);return Ok(());
 }
 if matches!(operation.kind,Kind::TrapExit|Kind::ReceiveExit){
  if let Err(fault)=owner.validate_actor(job.caller,plan.contract().actor_type_id){return Err((fault,job.effect));}
  if operation.kind==Kind::ReceiveExit{
   if let Err(fault)=owner.claim_exit(job.caller){return Err((fault,job.effect));}
   signals.push(ExitWait{caller:job.caller,effect:job.effect,permit:job.permit});return Ok(());
  }
  let [Value::Bool(enabled)]=job.effect.request().arguments.as_slice() else{return Err((invalid("trap_exit expects bool"),job.effect));};
  return match owner.trap_exit(job.caller,*enabled){Ok(old)=>{result(job.effect,Some(Value::Bool(old)),job.permit,ready);Ok(())},Err(fault)=>Err((fault,job.effect))};
 }
 if matches!(operation.kind,Kind::Spawn|Kind::SpawnScoped){
  let image=catalog.actor_image(&operation.actor);
  let spawned=if operation.kind==Kind::SpawnScoped{owner.spawn_scoped(job.caller,job.effect.task_scope(),Arc::clone(plan),image,mailbox)}else{owner.spawn_managed(Arc::clone(plan),image,mailbox,true,false)};
  return match spawned{
   Ok(actor)=>{result(job.effect,Some(Value::Record(vec![Value::U64(owner.domain()),Value::U64(actor.id())])),job.permit,ready);Ok(())},
   Err(error)=>Err((invalid(format!("Actor spawn admission: {error:?}")),job.effect)),
  };
 }
 if operation.kind==Kind::SuperviseStart{
  let arguments=job.effect.take_arguments();let [Value::Text(policy),Value::U64(limit),Value::U64(window),Value::U64(timeout),..]=arguments.as_slice() else{return Err((invalid("invalid startup supervision arguments"),job.effect));};
  let policy=match RestartPolicy::parse(policy){Ok(policy)=>policy,Err(fault)=>return Err((fault,job.effect))};
  let start=owner.supervise_start(job.caller,Arc::clone(plan),catalog.actor_image(&operation.actor),mailbox,policy,*limit,*window,operation.handler.unwrap(),arguments[4..].to_vec(),*timeout,job.effect.execution_options());
  return match start{Ok(id)=>{result(job.effect,Some(Value::Record(vec![Value::U64(owner.domain()),Value::U64(id)])),job.permit,ready);Ok(())},Err(fault)=>Err((fault,job.effect))};
 }
 if operation.kind==Kind::Supervise{
  let [Value::Text(policy),Value::U64(limit),Value::U64(window)]=job.effect.request().arguments.as_slice() else{return Err((invalid("invalid supervision arguments"),job.effect));};
  let policy=match RestartPolicy::parse(policy){Ok(policy)=>policy,Err(fault)=>return Err((fault,job.effect))};
  return match owner.supervise(job.caller,Arc::clone(plan),catalog.actor_image(&operation.actor),mailbox,policy,*limit,*window,job.effect.execution_options()){
   Ok(id)=>{result(job.effect,Some(Value::Record(vec![Value::U64(owner.domain()),Value::U64(id)])),job.permit,ready);Ok(())},
   Err(fault)=>Err((fault,job.effect)),
  };
 }
 if operation.kind==Kind::SuperviseShutdown{
  let [Value::Text(policy),Value::U64(limit),Value::U64(window),Value::U64(shutdown_ms)]=job.effect.request().arguments.as_slice() else{return Err((invalid("invalid supervision shutdown arguments"),job.effect));};
  let policy=match RestartPolicy::parse(policy){Ok(policy)=>policy,Err(fault)=>return Err((fault,job.effect))};
  return match owner.supervise_with_shutdown(job.caller,Arc::clone(plan),catalog.actor_image(&operation.actor),mailbox,policy,*limit,*window,*shutdown_ms,job.effect.execution_options()){
   Ok(id)=>{result(job.effect,Some(Value::Record(vec![Value::U64(owner.domain()),Value::U64(id)])),job.permit,ready);Ok(())},
   Err(fault)=>Err((fault,job.effect)),
  };
 }
 if operation.kind==Kind::Whereis{
  let [Value::Text(name)]=job.effect.request().arguments.as_slice() else{return Err((invalid("whereis expects name String"),job.effect));};
  return match owner.whereis(plan.contract().actor_type_id,name){
   Ok(slot)=>{let value=slot.map_or(Value::None,|slot|Value::Some(Box::new(Value::Record(vec![Value::U64(owner.domain()),Value::U64(slot)]))));result(job.effect,Some(value),job.permit,ready);Ok(())},
   Err(fault)=>Err((fault,job.effect)),
  };
 }
 let mut arguments=job.effect.take_arguments().into_iter();
 let Some(Value::Record(reference))=arguments.next() else{return Err((invalid("ActorRef carrier missing"),job.effect));};
 let [Value::U64(domain),Value::U64(slot)]=reference.as_slice() else{return Err((invalid("invalid ActorRef carrier"),job.effect));};
 if *domain!=owner.domain(){return Err((invalid("ActorRef belongs to a different runtime"),job.effect));}
 let actor_type=plan.contract().actor_type_id;
 match operation.kind{
  Kind::AdoptScoped=>{
   let source=match owner.scoped_source(job.caller,&job.effect.task_scope(),*slot,actor_type){Ok(source)=>source,Err(fault)=>return Err((fault,job.effect))};
   owner.mark_actor_used_io(job.caller);
   if let Some(io)=owner.io_handle(){return io.try_adopt(job.effect,Arc::downgrade(&source));}
   result(job.effect,None,job.permit,ready);return Ok(());
  },
  Kind::ControllingProcess=>{
   let Some(Value::U64(socket))=arguments.next()else{return Err((invalid("socket handle missing"),job.effect));};
   let target=match owner.remote_link_actor(*slot){Ok(target)if target.actor_type==actor_type=>target,_=>{
    result(job.effect,Some(Value::Err(Box::new(Value::Text("socket target Actor is closed or has a different type".into())))),job.permit,ready);return Ok(());
   }};
   target.mark_used_io();
   let io=match owner.io_handle(){
    Some(io)=>io,None=>return Err((invalid("socket transfer requires standard I/O"),job.effect)),
   };
   if let Some(caller)=job.effect.socket_owner().upgrade(){
    if let Some(res)=io.try_direct_transfer(socket,&caller,&target,Some(job.effect.execution_options())){
     let val=match res{
      Ok(())=>Value::Ok(Box::new(Value::Bool(true))),
      Err(msg)=>Value::Err(Box::new(Value::Text(msg))),
     };
     result(job.effect,Some(val),job.permit,ready);
     return Ok(());
    }
   }
   return io.try_transfer(job.effect,socket,Arc::downgrade(&target));
  },
  Kind::Register|Kind::Unregister=>{
   let Some(Value::Text(name))=arguments.next() else{return Err((invalid("register/unregister expects name String"),job.effect));};
   return match owner.register(*slot,actor_type,&name,operation.kind==Kind::Unregister){
    Ok(changed)=>{result(job.effect,Some(Value::Bool(changed)),job.permit,ready);Ok(())},Err(fault)=>Err((fault,job.effect)),
   };
  },
  Kind::Monitor=>return match owner.monitor(job.caller,*slot,actor_type){
   Ok(id)=>{result(job.effect,Some(Value::Record(vec![Value::U64(owner.domain()),Value::U64(id)])),job.permit,ready);Ok(())},Err(fault)=>Err((fault,job.effect)),
  },
  Kind::Demonitor=>return match owner.demonitor(job.caller,*slot,actor_type){Ok(removed)=>{result(job.effect,Some(Value::Bool(removed)),job.permit,ready);Ok(())},Err(fault)=>Err((fault,job.effect))},
  Kind::Down=>{
   let target=match owner.monitor_target(job.caller,*slot,actor_type){Ok(target)=>target,Err(fault)=>return Err((fault,job.effect))};
   if cycle(edges,job.caller,target){return Err((invalid("down would create an Actor wait cycle"),job.effect));}
   if let Err(fault)=owner.claim_down(job.caller,*slot,actor_type){return Err((fault,job.effect));}
   edges.insert(job.caller,target);waiting.push(DownWait{caller:job.caller,monitor:*slot,actor_type,effect:job.effect,permit:job.permit});return Ok(());
  },
  Kind::Link|Kind::Unlink=>return match owner.link(job.caller,*slot,actor_type,operation.kind==Kind::Unlink){
   Ok(changed)=>{let value=if operation.kind==Kind::Unlink{Some(Value::Bool(changed))}else{None};result(job.effect,value,job.permit,ready);Ok(())},Err(fault)=>Err((fault,job.effect)),
  },
  Kind::Exit=>{
   let Some(Value::Text(reason))=arguments.next() else{return Err((invalid("exit reason must be String"),job.effect));};
   if let Err(fault)=owner.exit_actor(*slot,actor_type,&reason,job.effect.execution_options()){return Err((fault,job.effect));}result(job.effect,None,job.permit,ready);return Ok(());
  },
  Kind::Child=>return match owner.child(job.caller,*slot,actor_type){
   Ok(id)=>{result(job.effect,Some(Value::Record(vec![Value::U64(owner.domain()),Value::U64(id)])),job.permit,ready);Ok(())},Err(fault)=>Err((fault,job.effect)),
  },
  Kind::ChildStatus=>return match owner.child_status(job.caller,*slot,actor_type){
   Ok(current)=>{let value=current.map_or(Value::None,|id|Value::Some(Box::new(Value::Record(vec![Value::U64(owner.domain()),Value::U64(id)]))));result(job.effect,Some(value),job.permit,ready);Ok(())},Err(fault)=>Err((fault,job.effect)),
  },
  Kind::ChildInfo=>return match owner.child_info(job.caller,*slot,actor_type){Ok(info)=>{result(job.effect,Some(info),job.permit,ready);Ok(())},Err(fault)=>Err((fault,job.effect))},
  Kind::ChildReady=>{
   let Some(Value::U64(timeout))=arguments.next() else{return Err((invalid("child_ready expects timeout milliseconds"),job.effect));};
   let Some(at)=Instant::now().checked_add(Duration::from_millis(timeout)) else{return Err((invalid("child_ready timeout overflow"),job.effect));};
   children.push(ChildWait{caller:job.caller,child:*slot,actor_type,effect:job.effect,permit:job.permit,at,restart:false});return Ok(());
  },
  Kind::SetChildShutdown=>{
   let Some(Value::U64(shutdown_ms))=arguments.next() else{return Err((invalid("set_child_shutdown expects shutdown_ms: u64"),job.effect));};
   if let Err(fault)=owner.set_child_shutdown(job.caller,*slot,actor_type,shutdown_ms){return Err((fault,job.effect));}
   result(job.effect,None,job.permit,ready);return Ok(());
  },
  Kind::TerminateChild=>return match owner.terminate_child(job.caller,*slot,actor_type){
   Ok(stopped)=>{result(job.effect,Some(Value::Bool(stopped)),job.permit,ready);Ok(())},Err(fault)=>Err((fault,job.effect)),
  },
  Kind::RestartChild=>return match owner.restart_child(job.caller,*slot,actor_type,job.effect.execution_options()){
   Ok(_)=>{let at=job.effect.deadline().unwrap_or_else(||Instant::now()+Duration::from_secs(30));children.push(ChildWait{caller:job.caller,child:*slot,actor_type,effect:job.effect,permit:job.permit,at,restart:true});Ok(())},Err(fault)=>Err((fault,job.effect)),
  },
  Kind::Unsupervise=>{
   if let Err(fault)=owner.unsupervise(job.caller,*slot,actor_type){return Err((fault,job.effect));}result(job.effect,None,job.permit,ready);return Ok(());
  },
  _=>{},
 }
 if operation.kind==Kind::Stop{
  if let Err(fault)=owner.stop_actor(*slot,plan.contract().actor_type_id,job.caller,job.effect.execution_options()){return Err((fault,job.effect));}
  result(job.effect,None,job.permit,ready);return Ok(());
 }
 if operation.kind==Kind::Call&&cycle(edges,job.caller,*slot){return Err((invalid("Actor call would create a wait cycle"),job.effect));}
 let handler=operation.handler.unwrap();let mut options=job.effect.execution_options();options.cancel=None;
 options.deadline=match (options.deadline,job.effect.deadline()){(Some(a),Some(b))=>Some(a.min(b)),(a,b)=>a.or(b)};
 let shape=plan.contract().handlers.iter().find(|candidate|candidate.id==handler).unwrap().output.clone();
 if operation.kind==Kind::SendAfter{
  let Some(Value::U64(delay_ms))=arguments.next() else{return Err((invalid("send_after expects delay_ms: u64"),job.effect));};
  let timer_id=match timers.schedule(delay_ms,ScheduledSend{caller:job.caller,slot:*slot,actor_type:plan.contract().actor_type_id,handler,arguments:arguments.collect(),shape,options}){
   Ok(id)=>id,Err(fault)=>return Err((fault,job.effect)),
  };
  result(job.effect,Some(Value::U64(timer_id)),job.permit,ready);
  return Ok(());
 }
 let arguments=arguments.collect();
 let actor_type=plan.contract().actor_type_id;
 let admitted=if operation.kind==Kind::Call{
  owner.admit_sync_call(*slot,actor_type,handler,arguments,options)
 }else{owner.admit(*slot,actor_type,handler,arguments,options)};
 let call=match admitted{Ok(call)=>call,Err(fault)=>return Err((fault,job.effect))};
 if call.service_control(){job.permit.control();}
 if operation.kind==Kind::Send{
  result(job.effect,None,job.permit.clone(),ready);
  pending.push_back(Pending{caller:job.caller,call,effect:None,shape,permit:job.permit});
 }else{
  edges.insert(job.caller,*slot);
  let entry=Pending{caller:job.caller,call,effect:Some(job.effect),shape,permit:job.permit};
  if pending.is_empty()&&ready.is_empty(){
   // A short call may have completed inline. Reuse the ordinary retire
   // and publication path without another driver wake/sweep.
   if let Some(entry)=finish_pending(entry,edges,ready,handle){pending.push_back(entry);}
   if let Some(entry)=ready.pop_front().and_then(|entry|entry.deliver(handle)){ready.push_back(entry);}
  }else{pending.push_back(entry);}
 }
 Ok(())
}
fn run(owner:Weak<Owner>,mailbox:usize,handle:Handle,receiver:mpsc::Receiver<Command>,node:Option<cel_distributed::rpc_node::Node>){
 if let (Some(owner),Some(node))=(owner.upgrade(),node.as_ref()){
  owner.pg.attach(node.endpoint.handle());
 }
 let mut references=references::State::new(mailbox,node.as_ref().map(|node|handle.bind_node_handle(node.endpoint.handle())));
 if let Some(node)=node.as_ref(){references.set_node_control(node.control());}
 let mut pending=VecDeque::new();let mut waiting=Vec::new();let mut signals=Vec::new();let mut children=Vec::new();let mut edges=HashMap::new();let mut ready=VecDeque::new();
 const LOCAL_ACTOR_COMMAND_BATCH:usize=64;
 let mut timers=ActorTimers::new();
 let mut shell_update=None;
 let mut batch:Vec<Job>=Vec::with_capacity(LOCAL_ACTOR_COMMAND_BATCH);
 while !handle.shared.closed.load(Ordering::Acquire){
  let mut disconnected=false;
  let mut stop_batching=false;
  match receiver.recv_timeout(timers.next_wait()){
   Ok(Command::Job(job))=>batch.push(job),
   Ok(Command::Wake)=>{handle.shared.wake_pending.store(false,Ordering::Release);},
   Ok(Command::AttachNode(node,root,reply))=>{
    let attached=references.attach_node(handle.bind_node_handle(node.clone()),root);
    if attached.is_ok(){if let Some(owner)=owner.upgrade(){owner.pg.attach(node);}}
    let _=reply.try_send(attached);
   },
   Ok(Command::BindExport(address,root,reply))=>{let _=reply.try_send(references.bind_export(address,root));},
   Ok(Command::InstallShellCatalog(install))=>{
    if shell_update.is_some(){let _=install.reply.try_send(Err(invalid("a Shell Actor update is already queued")));}
    else{match ShellPublication::prepare(&handle,&install){
     Ok(update)=>if let Some(owner)=owner.upgrade(){
      owner.pause_shell_migration(&update);
      shell_update=Some((update,install.reply));
     }else{let _=install.reply.try_send(Err(Fault::Cancelled));},
     Err(fault)=>{let _=install.reply.try_send(Err(fault));}
    }}
    stop_batching=true;
   },
   Err(mpsc::RecvTimeoutError::Timeout)=>{stop_batching=true;},
   Err(mpsc::RecvTimeoutError::Disconnected)=>break,
  }
  while !stop_batching&&batch.len()<LOCAL_ACTOR_COMMAND_BATCH{
   match receiver.try_recv(){
    Ok(Command::Job(job))=>batch.push(job),
    Ok(Command::Wake)=>{handle.shared.wake_pending.store(false,Ordering::Release);},
    Ok(Command::AttachNode(node,root,reply))=>{
     let attached=references.attach_node(handle.bind_node_handle(node.clone()),root);
     if attached.is_ok(){if let Some(owner)=owner.upgrade(){owner.pg.attach(node);}}
     let _=reply.try_send(attached);
    },
    Ok(Command::BindExport(address,root,reply))=>{let _=reply.try_send(references.bind_export(address,root));},
    Ok(Command::InstallShellCatalog(install))=>{
     if shell_update.is_some(){let _=install.reply.try_send(Err(invalid("a Shell Actor update is already queued")));}
     else{match ShellPublication::prepare(&handle,&install){
      Ok(update)=>if let Some(owner)=owner.upgrade(){
       owner.pause_shell_migration(&update);
       shell_update=Some((update,install.reply));
      }else{let _=install.reply.try_send(Err(Fault::Cancelled));},
      Err(fault)=>{let _=install.reply.try_send(Err(fault));}
     }}
     break;
    },
    Err(mpsc::TryRecvError::Empty)=>break,
    Err(mpsc::TryRecvError::Disconnected)=>{disconnected=true;break;},
   }
  }
  // Sweep once per drained batch: a later mailbox turn cannot inherit
  // a stale wait edge from an earlier, already-completed invocation.
  sweep(&mut pending,&mut edges,&mut ready,&handle);
  // Release canceled claims before another receive checks an immediate
  // timeout; a canceled delivery must not hide the original queue head.
  ready.retain(|entry|entry.reference.is_none()&&entry.start.is_none()&&entry.watch.is_none()&&entry.link_exit.is_none()||entry.reply.as_ref().is_some_and(Reply::is_pending));
  if let Some(live)=owner.upgrade(){live.reap_scoped();live.reap_stopped();timers.sweep(&live,&mut pending,&handle);sweep_down(&live,&owner,&mut waiting,&mut edges,&mut ready);sweep_exit(&live,&owner,&mut signals,&mut ready);sweep_children(&live,&mut children,&mut ready);references.sweep(&live,&handle,&mut ready);}
  for _ in 0..ready.len(){
   if let Some(entry)=ready.pop_front().unwrap().deliver(&handle){ready.push_back(entry);}
  }
  if !batch.is_empty(){
   let Some(live)=owner.upgrade() else{
    for job in batch.drain(..){job.effect.cancel_wait();}
    break;
   };
   let catalog=Arc::clone(&crate::lock(&handle.shared.catalog));
   let prev_waiting=waiting.len();
   let prev_signals=signals.len();
   let prev_children=children.len();
   for job in batch.drain(..){
    if job.effect.is_pending(){
     if let Err((fault,effect))=route(&live,&handle,&catalog,mailbox,job,&mut pending,&mut waiting,&mut signals,&mut children,&mut edges,&mut ready,&mut references,&mut timers){handle.failure(fault.clone());effect.fail(fault);}
    }else{job.effect.cancel_wait();}
   }
   // Immediately satisfy newly registered waiters whose target already arrived
   // and deliver newly produced replies without an extra Wake round-trip.
   if waiting.len()>prev_waiting{sweep_down(&live,&owner,&mut waiting,&mut edges,&mut ready);}
   if signals.len()>prev_signals{sweep_exit(&live,&owner,&mut signals,&mut ready);}
   if children.len()>prev_children{sweep_children(&live,&mut children,&mut ready);}
   if references.has_waiters(){references.sweep(&live,&handle,&mut ready);}
   for _ in 0..ready.len(){
    if let Some(entry)=ready.pop_front().unwrap().deliver(&handle){ready.push_back(entry);}
   }
   if !ready.is_empty(){handle.wake();}
  }
  // Even a cancelled effect must allow a queued update to check its deadline.
  // No Owner Arc survives the blocking receive at the top of the loop.
  if let Some(owner)=owner.upgrade(){
   if let Some((update,reply))=shell_update.take(){
    // Keep serving effects while current Handlers drain. Only this driver
    // publishes, so spawning and catalog cutover stay serialized.
    match owner.poll_shell_catalog(&handle,&update){
     Ok(false)=>shell_update=Some((update,reply)),
     result=>{owner.resume_shell_migration(&update);let _=reply.try_send(result.map(|_|()));}
    }
   }
  }else{break;}
  if disconnected{break;}
 }
 if let Some((update,reply))=shell_update.take(){
  if let Some(owner)=owner.upgrade(){owner.resume_shell_migration(&update);}
  let _=reply.try_send(Err(Fault::Cancelled));
 }
 handle.close();
 for entry in pending{entry.call.cancel();handle.collect(entry.call.report());if let Some(effect)=entry.effect{effect.cancel_wait();}}
 for entry in waiting{entry.effect.cancel_wait();}
 for entry in signals{entry.effect.cancel_wait();}
 for entry in children{entry.effect.cancel_wait();}
 for command in receiver.try_iter(){if let Command::Job(job)=command{job.effect.cancel_wait();}}
 ready.clear();drop(references);
 if let Some(node)=&node{let _=node.endpoint.handle().flush_monitor_events(Duration::from_millis(250));}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compile_catalog(src: &str, version: u32, previous: Option<&Catalog>) -> Catalog {
        let mut program = celc_parser::parse(src).expect("parse program");
        if let Some(prev) = previous {
            prev.align_member_ids(&mut program);
        }
        let prepared = celc_actor::local_actor::prepare(&program).expect("prepare local actor");
        let mut release = [0u8; 32];
        release[..4].copy_from_slice(&version.to_le_bytes());
        let image = Arc::new(CodeImage::new(u64::from(version), release, version, ()));
        Catalog::compile_aligned(&prepared, image, previous).expect("compile catalog")
    }

    #[test]
    fn catalog_upgrade_prebuild_validates_compatibility_and_refreshes_routes() {
        let v1_src = r#"
actor Counter {
    state { count: u64 = 0 }
    Bump(delta: u64): u64 ->
        state.count += delta,
        return state.count
    .
}
actor Client {
    state {}
    Run(c: ActorRef<Counter>): u64 ->
        send(c, Counter::Bump(1)),
        return call(c, Counter::Bump(2))
    .
}
"#;
        let v2_additive_src = r#"
actor Counter {
    state { count: u64 = 0, tag: u64 = 1 }
    Bump(delta: u64): u64 ->
        state.count += delta,
        return state.count
    .
    Reset(): u64 ->
        state.count = 0,
        return 0
    .
}
actor Client {
    state {}
    Run(c: ActorRef<Counter>): u64 ->
        send(c, Counter::Bump(1)),
        send(c, Counter::Reset()),
        _ = call(c, Counter::Bump(2)),
        return call(c, Counter::Reset())
    .
}
"#;
        let v2_removed_actor_src = r#"
actor Other {
    state { x: u64 = 0 }
    Ping(): u64 -> return 1 .
}
"#;

        let c1 = compile_catalog(v1_src, 1, None);
        let c2 = compile_catalog(v2_additive_src, 2, Some(&c1));
        let c_bad = compile_catalog(v2_removed_actor_src, 2, Some(&c1));

        // Additive upgrade passes require_additive; check_publication returns Ok(false)
        // meaning no state-migration hook is required for the newly added default-initialized field.
        c1.require_additive(&c2).expect("additive upgrade should be accepted");
        let needs_migration = c1.check_publication(&c2).expect("publication check");
        assert!(!needs_migration, "additive default field should not require state migration");

        // Removing an existing actor fails both require_additive and prepare_publication.
        assert!(c1.require_additive(&c_bad).is_err());
        assert!(c1.prepare_publication(&c_bad).is_err());

        // Prebuilt route tables pick up the newly added Counter::Reset operation while retaining Counter::Bump.
        let sends_v1 = build_direct_sends(&c1);
        let sends_v2 = build_direct_sends(&c2);
        let counter_v2 = c2.plans()["Counter"].contract();
        let bump_id = counter_v2.handlers.iter().find(|h| h.name == "Bump").expect("Bump handler").id;
        let reset_id = counter_v2.handlers.iter().find(|h| h.name == "Reset").expect("Reset handler").id;
        let counter_type = counter_v2.actor_type_id;

        assert_eq!(sends_v2.len(), sends_v1.len() + 1, "expected exactly 1 new direct send route");
        assert!(sends_v1.values().any(|&v| v == (counter_type, bump_id)), "v1 must route Bump send");
        assert!(sends_v2.values().any(|&v| v == (counter_type, bump_id)), "v2 must keep Bump send");
        assert!(sends_v2.values().any(|&v| v == (counter_type, reset_id)), "v2 must add Reset send");

        let refs_v1 = build_direct_refs(&c1);
        let refs_v2 = build_direct_refs(&c2);
        assert_eq!(refs_v2.calls.len(), refs_v1.calls.len() + 1, "expected exactly 1 new direct call route");
        assert!(refs_v1.calls.values().any(|&v| v == (counter_type, bump_id)), "v1 must route Bump call");
        assert!(refs_v2.calls.values().any(|&v| v == (counter_type, bump_id)), "v2 must keep Bump call");
        assert!(refs_v2.calls.values().any(|&v| v == (counter_type, reset_id)), "v2 must add Reset call");
    }
}
