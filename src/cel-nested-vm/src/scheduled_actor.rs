//! Scheduler-owned Owned async Actors. A waiting Handler retains its exclusive
//! turn and code pin, while relinquishing its scheduler token. The service
//! owns a bounded registry and clock, and closes all Actors on VM shutdown.
use std::collections::{BTreeMap,HashMap};
use std::sync::{Arc,Mutex,MutexGuard,Weak,mpsc};
use std::sync::atomic::{AtomicBool,AtomicU64,AtomicUsize,Ordering};
use std::time::{Duration,Instant};
use cel_code_lifetime::CodeImage;
use cel_runtime::{Vm,RuntimeError};
use cel_scheduler::{Runnable,SchedulerHandle};
use cel_schema::Value as WireValue;
use celc_mir::{sum_layout::{Value,ValueShape},value_wire};
use crate::{Fault,async_actor::{Actor,Plan,Poll,Rejected,MailboxQuota,MailboxReservation},owned_async::{Options,AwaitTicket,AwaitRequest}};
use crate::wait_registry::{WaitRegistry,WaitTicket,WaitSource,WaitEvent,WaitError,WaitStats,Wake,LocalReply,Packet4Reply};
use crate::wait_timer::TimerDriver;
#[path="actor_lifecycle.rs"]
mod lifecycle;
pub use lifecycle::{ExitReason,RestartPolicy,RestartStrategy,LifecycleStats};
/// Unified domain-level memory & resource attribution (`MEM-16` / `AUD-17`).
/// Keeps Actor lifecycle counts, shared table payload/overhead/reserved/reclaim stats,
/// and wait/timer/RPC reply buffer stats strictly separated (never summing incompatible units).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DomainMemoryAttribution {
 pub lifecycle: LifecycleStats,
 pub tables: crate::concurrent::TableMemoryAttribution,
 pub waits: WaitStats,
}
pub use crate::async_actor::{Upgrade,UpgradeStatus};

fn lock<T>(mutex:&Mutex<T>)->MutexGuard<'_,T>{mutex.lock().unwrap_or_else(|p|p.into_inner())}
fn invalid(message:impl Into<String>)->Fault{Fault::InvalidValue(message.into())}
fn fresh_publication_id()->Result<u64,Fault>{
 static PUBLICATION_NEXT:AtomicU64=AtomicU64::new(1);
 PUBLICATION_NEXT.try_update(Ordering::Relaxed,Ordering::Relaxed,|n|{
  (n<u64::MAX).then_some(n+1)
 }).map_err(|_|invalid("publication identity exhausted"))
}
#[derive(Clone,Debug)]
pub struct Config{
 pub max_actors:usize,pub tick:Duration,pub await_timeout:Duration,pub frame:Options,
 pub process:crate::process::Context,
 pub service:Option<ServicePolicy>,
}
#[derive(Clone,Debug)]
pub struct ServicePolicy{pub control_handlers:std::collections::BTreeSet<(u128,u32)>,pub request_timeout:Duration}
#[derive(Clone,Debug)]
pub struct ActorDiagnostic{
 pub directory_hash:Option<[u8;32]>,
 pub turn_id:Option<u64>,
 pub id:u64,pub actor_type:u128,pub status:&'static str,pub pending:Option<usize>,pub handler:Option<String>,
 pub code_version:Option<u64>,pub schema_version:Option<u32>,pub release:Option<[u8;32]>,
 pub deadline_ms:Option<u64>,pub stack:Vec<crate::owned_async::FrameLocation>,
}
impl Default for Config{
 fn default()->Self{Self{max_actors:1_048_576,tick:Duration::from_millis(5),
  await_timeout:Duration::from_secs(30),frame:Options::default(),process:Default::default(),service:None}}
}
#[derive(Debug)]
pub enum Error{InvalidConfig,Closed,Full,Runtime(RuntimeError),Registry(WaitError),Clock(String),Io(String),Actor(Fault)}
struct ActorsState{closed:bool}
#[path="scheduled_actor_upgrade.rs"] mod group_upgrade;
#[cfg(test)]
#[path="process_reply_tests.rs"] mod process_reply_tests;
#[path="scheduled_actor_release.rs"] mod release;
#[cfg(test)]
#[path="service_resource_tests.rs"] mod service_resource_tests;
pub use release::{CatalogUpdate,CatalogUpgrade,ReleasePhase};
pub const SHELL_ENTRY_ACTOR:&str="__cel_shell_actor_entry";
#[path="actor_directory.rs"] mod actor_directory;
type ActorDirectory=actor_directory::Directory<ScheduledActor>;
// Most direct sends inherit Actor defaults. Allocate an options record only
// when the sender actually overrides those defaults.
struct DirectExtra{options:Option<Box<Options>>,reservation:Option<MailboxReservation>}
struct DirectMessage{handler:u32,arguments:crate::owned_async::DirectArgs,extra:Option<Box<DirectExtra>>}
impl DirectMessage{
 #[inline]
 fn new(handler:u32,arguments:crate::owned_async::DirectArgs,options:Option<Options>,reservation:Option<MailboxReservation>)->Self{
  let extra=if options.is_none()&&reservation.is_none(){
   None
  }else{
   Some(Box::new(DirectExtra{options:options.map(Box::new),reservation}))
  };
  Self{handler,arguments,extra}
 }
}
// The marker is a real node in the original FIFO. The reserved call
// remains under the actor lock so cancellation can retire it immediately.
enum Ingress{Send(DirectMessage),SendU64{handler:u32,value:u64},SendScalars{handler:u32,meta:u32,values:[u64;4]},SendFlat{handler:u32,payload:Box<crate::cranelift_jit::flat_msg::FlatJitPayload>},Host(u64)}
const _: () = assert!(std::mem::size_of::<Ingress>() <= 64);

#[cfg(test)]
#[test]
fn inline_scalars_roundtrip_tuple_and_record() {
    use crate::owned_async::{DirectArgs, InlineScalars};
    let tuple = [Value::U64(42), Value::I64(-7), Value::Bool(true), Value::U64(u64::MAX)];
    let packed = InlineScalars::from_slice(&tuple, false).expect("pack 4-scalar tuple");
    assert_eq!(packed.len(), 4);
    assert!(!packed.is_record());
    assert!(packed.single_u64().is_none());
    let DirectArgs::Many(unpacked) = packed.into_direct_args() else {
        panic!("expected DirectArgs::Many");
    };
    assert_eq!(unpacked, tuple);

    let fields = [Value::U64(99), Value::I64(-123), Value::Bool(false)];
    let rec = InlineScalars::from_slice(&fields, true).expect("pack 3-field scalar record");
    assert_eq!(rec.len(), 3);
    assert!(rec.is_record());
    let DirectArgs::One(Value::Record(unpacked_fields)) = rec.into_direct_args() else {
        panic!("expected DirectArgs::One(Value::Record)");
    };
    assert_eq!(unpacked_fields, fields);

    let one = InlineScalars::from_slice(&[Value::U64(7)], false).expect("pack single u64");
    assert_eq!(one.single_u64(), Some(7));
}

// The first send still wakes immediately. Only the verified scalar loop,
// on an unbounded target, can stage at most 64 messages under its release
// admission ticket. Each node is handled individually after publication.
struct BoundSend<'a>{
 target:Arc<ScheduledActor>,ticket:release::GateTicket<'a>,handler:u32,
 pending:u8,value:u64,first:bool,chain:bool,congested:bool,
}
impl BoundSend<'_>{
 #[inline]
 fn flush_batch(&mut self,value:u64,count:u32)->Result<(),Fault>{
  let _ticket=&self.ticket;
  let handler=self.handler;
  let approx=self.target.direct_inbox.push_unbounded_chain((0..count).map(|_|Ingress::SendU64{handler,value}))
   .map_err(|_|Fault::Cancelled)?;
  if approx>=4096{
   self.congested=true;
  }
  if self.target.env.trace.is_enabled(){for _ in 0..count{self.target.env.trace.record(self.target.id,"send",Some(handler));}}
  self.target.schedule_inbox();
  Ok(())
 }
}
impl crate::owned_async::ScalarSendRoute for BoundSend<'_>{
 fn send(&mut self,value:u64)->Result<(),Fault>{
  if !self.chain||self.first{
   self.first=false;
   return self.target.send_admitted(self.handler,crate::owned_async::DirectArgs::One(Value::U64(value)),None);
  }
  if self.pending!=0&&self.value!=value{self.finish()?;}
  self.value=value;
  self.pending+=1;
  if self.pending==64{self.finish()?;}
  Ok(())
 }
 fn send_repeat(&mut self,value:u64,count:u32)->Result<u32,Fault>{
  if count==0{return Ok(0);}
  if !self.chain{
   let mut sent=0u32;
   while sent<count{
    self.target.send_admitted(self.handler,crate::owned_async::DirectArgs::One(Value::U64(value)),None)?;
    sent+=1;
   }
   return Ok(sent);
  }
  let mut sent=0u32;
  if self.first{
   self.first=false;
   self.target.send_admitted(self.handler,crate::owned_async::DirectArgs::One(Value::U64(value)),None)?;
   sent=1;
  }
  if self.pending!=0{self.finish()?;}
  while sent<count&&!self.congested{
   let chunk=(count-sent).min(64);
   self.flush_batch(value,chunk)?;
   sent+=chunk;
  }
  Ok(sent)
 }
 fn finish(&mut self)->Result<(),Fault>{
  let pending=std::mem::take(&mut self.pending);
  if pending==0{return Ok(());}
  self.flush_batch(self.value,u32::from(pending))
 }
 fn congested(&self)->bool{self.congested}
}
// An earlier successful prefix must publish even when a later fuel or
// cancellation check returns early. The earlier error remains authoritative.
impl Drop for BoundSend<'_>{fn drop(&mut self){let _=crate::owned_async::ScalarSendRoute::finish(self);}}

#[path="scheduled_actor/observer_trace.rs"] pub(crate) mod observer_trace;
struct ActorEnv{
 trace:Arc<observer_trace::Trace>,
 code:code::Driver,
 concurrent:Arc<crate::concurrent::Registry>,
 scheduler:SchedulerHandle,
 waits:Arc<WaitRegistry>,
 exits:Arc<Mutex<Vec<u64>>>,
 timeout:Duration,
 defaults:Arc<Options>,
 io:Option<crate::std_io::Handle>,
 process:crate::process::Context,
 local:std::sync::OnceLock<crate::local_actor::Handle>,
 gate:Arc<release::Gate>,
 misc_next:AtomicU64,
}
impl ActorEnv{
 #[inline]
 pub(super) fn fresh_misc_id(&self)->Result<u64,Fault>{
  self.misc_next.try_update(Ordering::Relaxed,Ordering::Relaxed,|n|{
   (n<u64::MAX).then_some(n+1)
  }).map_err(|_|invalid("scheduled await identity exhausted"))
 }
}
mod pg;
const SCOPED_REAP_BUDGET:usize=128;
#[derive(Default)]
struct ScopedRegistry{
 entries:BTreeMap<u64,(u64,Weak<AtomicBool>)>,
 by_parent:HashMap<u64,Vec<u64>>,
 scan_cursor:u64,
}
impl ScopedRegistry{
 fn clear(&mut self){self.entries.clear();self.by_parent.clear();self.scan_cursor=0;}
 fn len(&self)->usize{self.entries.len()}
 fn is_empty(&self)->bool{self.entries.is_empty()}
 fn insert(&mut self,child:u64,parent:u64,scope:Weak<AtomicBool>){
  self.entries.insert(child,(parent,scope));
  self.by_parent.entry(parent).or_default().push(child);
 }
 fn get(&self,child:&u64)->Option<&(u64,Weak<AtomicBool>)>{self.entries.get(child)}
 fn remove_child(&mut self,child:u64){
  if let Some((parent,_))=self.entries.remove(&child){
   if let Some(children)=self.by_parent.get_mut(&parent){
    if let Some(pos)=children.iter().position(|&c|c==child){children.swap_remove(pos);}
    if children.is_empty(){self.by_parent.remove(&parent);}
   }
  }
 }
 fn take_parent_children(&mut self,parent:u64)->Vec<u64>{
  let Some(children)=self.by_parent.remove(&parent) else{return Vec::new();};
  for &child in &children{self.entries.remove(&child);}
  children
 }
}
pub(crate) struct Owner{
 pub(crate) pg:pg::Groups,
 names:lifecycle::NameRegistry,
 env:Arc<ActorEnv>,
 concurrent:Arc<crate::concurrent::Registry>,
 events:Arc<crate::service_events::Journal>,
 directory:ActorDirectory,
 // Separate exit event queue avoids taking the Owner execution/lifecycle
 // seal from an Actor worker that is currently holding its state lock.
 exits:Arc<Mutex<Vec<u64>>>,
 this:Weak<Owner>,
 actors:std::sync::RwLock<ActorsState>,life:std::sync::RwLock<lifecycle::Lifecycle>,scoped:Mutex<ScopedRegistry>,scheduler:SchedulerHandle,waits:Arc<WaitRegistry>,
 timer:Mutex<Option<TimerDriver>>,config:Config,defaults:Arc<Options>,
 io:Mutex<Option<crate::std_io::Driver>>,
 local:Mutex<Option<crate::local_actor::Driver>>,domain:u64,lifecycle_reports:AtomicUsize,direct_exits:AtomicU64,closed_atomic:AtomicBool,gate:Arc<release::Gate>,
 idle_reclaim_cursor:AtomicU64,idle_reclaim_ticks:AtomicU64,scoped_count:AtomicUsize,
}
impl Owner{
 #[inline]
 fn read_actors(&self)->std::sync::RwLockReadGuard<'_,ActorsState>{self.actors.read().unwrap_or_else(|e|e.into_inner())}
 #[inline]
 fn write_actors(&self)->std::sync::RwLockWriteGuard<'_,ActorsState>{self.actors.write().unwrap_or_else(|e|e.into_inner())}
 #[inline]
 fn read_life(&self)->std::sync::RwLockReadGuard<'_,lifecycle::Lifecycle>{self.life.read().unwrap_or_else(|e|e.into_inner())}
 #[inline]
 fn write_life(&self)->std::sync::RwLockWriteGuard<'_,lifecycle::Lifecycle>{self.life.write().unwrap_or_else(|e|e.into_inner())}
 fn flush_actor_stats(&self){
  let actors=self.directory.snapshot_values();
  for actor in actors{lock(&actor.state).core.flush_unreported_stats();}
 }
 fn close(&self){
  let (actors,starts)={
   let mut actors=self.write_actors();if actors.closed{return;}actors.closed=true;self.closed_atomic.store(true,Ordering::Release);
   let mut life=self.write_life();let starts=life.take_start_calls();life.clear();self.names.clear();
   lock(&self.scoped).clear();self.scoped_count.store(0,Ordering::Release);(self.directory.clear_returning(),starts)
  };
  for actor in &actors{actor.shutdown();}
  lock(&self.exits).clear();
  self.collect_start_reports(starts.into_iter().map(|call|{call.cancel();call.report()}).collect());
  self.waits.close();
  self.env.code.close();
  self.config.process.poll();
  let local=lock(&self.local).take();drop(local);
  let io=lock(&self.io).take();drop(io);
  let timer=lock(&self.timer).take();drop(timer);
  // Every Actor has retired its handles. Drain large table destructors outside
  // the owner seal and Actor locks before reporting shutdown completion.
  self.concurrent.finish();
 }
 pub(crate) fn domain(&self)->u64{self.domain}
 pub(crate) fn mark_actor_used_io(&self,id:u64){if let Some(actor)=self.directory.get(id){actor.mark_used_io();}}
 /// A remote call from a long-lived control frame is finite business work.
 /// Never propagate the rolling control budget to its pending request.
 pub(crate) fn remote_options(&self,mut options:Options)->Options{
  if let (Some(policy),Some(parent))=(&self.config.service,&options.shared){
   if parent.is_control(){
    options.shared=Some(parent.fork_service(false));
    let at=Instant::now()+policy.request_timeout;
    options.deadline=Some(options.deadline.map_or(at,|old|old.min(at)));
   }
  }
  options
 }
 pub(crate) fn shutdown_requested(&self)->bool{self.config.process.requested()}
 pub(crate) fn io_handle(&self)->Option<crate::std_io::Handle>{lock(&self.io).as_ref().map(|driver|driver.handle())}
 pub(crate) fn actor_live(&self,id:u64)->bool{!self.closed_atomic.load(Ordering::Acquire)&&self.directory.get(id).is_some_and(|actor|!actor.is_closed())}
 pub(super) fn live_actor_for_pg(&self,id:u64)->Option<Arc<ScheduledActor>>{if self.closed_atomic.load(Ordering::SeqCst){return None;}self.directory.get(id).filter(|actor|!actor.is_closed_seqcst())}
 pub(crate) fn spawn_scoped(&self,parent:u64,scope:Weak<AtomicBool>,plan:Arc<Plan>,image:Arc<CodeImage>,capacity:usize)->Result<Arc<ScheduledActor>,Error>{
  if !scope.upgrade().is_some_and(|flag|flag.load(Ordering::Acquire)){return Err(Error::Closed);}
  let actor=self.spawn_managed(plan,image,capacity,false,true)?;
  {let mut s=lock(&self.scoped);s.insert(actor.id,parent,scope);self.scoped_count.store(s.len(),Ordering::Release);}Ok(actor)
 }
 pub(crate) fn scoped_source(&self,parent:u64,scope:&Weak<AtomicBool>,child:u64,kind:u128)->Result<Arc<ScheduledActor>,Fault>{
  let scoped=lock(&self.scoped);
  if !scoped.get(&child).is_some_and(|(owner,current)|*owner==parent&&Weak::ptr_eq(current,scope)){return Err(invalid("task does not belong to the current invocation"));}
  drop(scoped);
  self.directory.get(child).filter(|actor|actor.actor_type==kind&&!actor.is_closed()).ok_or(Fault::Cancelled)
 }
 pub(crate) fn retire_scoped_for_exited(&self,exited:&[Arc<ScheduledActor>]){
  if exited.is_empty()||self.scoped_count.load(Ordering::Acquire)==0{return;}
  let to_stop={
   let mut scoped=lock(&self.scoped);
   if scoped.is_empty(){self.scoped_count.store(0,Ordering::Release);return;}
   let mut actors=Vec::new();
   for actor in exited{
    let id=actor.id;
    scoped.remove_child(id);
    for child_id in scoped.take_parent_children(id){
     if let Some(child)=self.directory.get(child_id){actors.push(child);}
    }
   }
   self.scoped_count.store(scoped.len(),Ordering::Release);
   actors
  };
  for actor in to_stop{actor.stop_with_reason(ExitReason::Shutdown);}
 }
 pub(crate) fn reap_scoped(&self){
  if self.scoped_count.load(Ordering::Acquire)==0{return;}
  let to_stop={
   let mut scoped=lock(&self.scoped);
   if scoped.is_empty(){self.scoped_count.store(0,Ordering::Release);return;}
   let mut retired=Vec::new();
   let mut scanned=0usize;
   let mut last_id=0u64;
   let start=scoped.scan_cursor;
   let mut reached_end=true;
   for (&id,(parent,scope)) in scoped.entries.range((std::ops::Bound::Excluded(start),std::ops::Bound::Unbounded)){
    last_id=id;
    scanned+=1;
    if !self.directory.contains_key(id)||!self.directory.contains_key(*parent)||scope.upgrade().is_none_or(|live|!live.load(Ordering::Acquire)){
     retired.push(id);
    }
    if scanned>=SCOPED_REAP_BUDGET{reached_end=false;break;}
   }
   if reached_end&&start!=0&&scanned<SCOPED_REAP_BUDGET{
    let rem=SCOPED_REAP_BUDGET-scanned;
    let mut wrap_scanned=0usize;
    for (&id,(parent,scope)) in scoped.entries.range(..=start){
     last_id=id;
     wrap_scanned+=1;
     if !self.directory.contains_key(id)||!self.directory.contains_key(*parent)||scope.upgrade().is_none_or(|live|!live.load(Ordering::Acquire)){
      retired.push(id);
     }
     if wrap_scanned>=rem{reached_end=false;break;}
    }
   }
   scoped.scan_cursor=if reached_end{0}else{last_id};
   let mut actors=Vec::with_capacity(retired.len());
   for id in retired{
    scoped.remove_child(id);
    if let Some(actor)=self.directory.get(id){actors.push(actor);}
   }
   self.scoped_count.store(scoped.len(),Ordering::Release);
   actors
  };
  for actor in to_stop{actor.stop_with_reason(ExitReason::Shutdown);}
 }
 pub(crate) fn admit(&self,id:u64,actor_type:u128,handler:u32,arguments:Vec<Value>,options:Options)->Result<Call,Fault>{
  self.admit_message(id,actor_type,handler,arguments,options,true,false).map_err(|rejected|rejected.fault)
 }
 pub(crate) fn admit_sync_call(&self,id:u64,actor_type:u128,handler:u32,arguments:Vec<Value>,options:Options)->Result<Call,Fault>{
  self.admit_message(id,actor_type,handler,arguments,options,true,true).map_err(|rejected|rejected.fault)
 }
 pub(crate) fn admit_local(&self,id:u64,actor_type:u128,handler:u32,arguments:Vec<Value>,options:Options)->Result<LocalCall,Fault>{
  let _gate=self.gate.admit(true)?;
  let target=self.directory.get(id).filter(|actor|actor.actor_type==actor_type)
   .ok_or_else(||invalid("stale ActorRef or Actor type mismatch"))?;
  let mut options=options;let mut scope=None;
  if let (Some(policy),Some(parent))=(&self.config.service,&options.shared){
   if parent.is_control(){
    let control=policy.control_handlers.contains(&(actor_type,handler));
    let budget=parent.fork_service(control);
    if !control{
     let at=Instant::now()+policy.request_timeout;
     options.deadline=Some(options.deadline.map_or(at,|old|old.min(at)));
     scope=Some(Arc::clone(&budget));
    }
    options.shared=Some(budget);
   }
  }
  let mut call=target.admit_local_unguarded(handler,arguments,&mut options,0).map_err(|r|r.fault)?;
  if let Some(budget)=scope{call.scope=Some((budget,self.this.clone()));}
  Ok(call)
 }
 fn admit_message(&self,id:u64,actor_type:u128,handler:u32,arguments:Vec<Value>,options:Options,continuation:bool,inline_leaf:bool)->Result<Call,Rejected>{
  let _gate=match self.gate.admit(continuation){Ok(g)=>g,Err(fault)=>return Err(Rejected{fault,arguments})};
  // Close, removal and message admission share this seal. No Actor path
  // acquires the owner lock while holding its own execution mutex.
  let actors=self.read_actors();if actors.closed{return Err(Rejected{fault:Fault::Cancelled,arguments});}
  let Some(target)=self.directory.get(id).filter(|actor|actor.actor_type==actor_type) else{
   return Err(Rejected{fault:invalid("stale ActorRef or Actor type mismatch"),arguments});
  };
  let mut options=options;let mut scope=None;
  if let (Some(policy),Some(parent))=(&self.config.service,&options.shared){
   if parent.is_control(){
    let control=policy.control_handlers.contains(&(actor_type,handler));
    let budget=parent.fork_service(control);
    if !control{
     let at=Instant::now()+policy.request_timeout;
     options.deadline=Some(options.deadline.map_or(at,|old|old.min(at)));
     scope=Some(Arc::clone(&budget));
    }
    options.shared=Some(budget);
   }
  }
  let isolated=self.read_life().isolates_failure(id);
  let mut call=if inline_leaf{
   // Admission is still fenced by the Owner. Release its directory lock
   // before executing the already-admitted turn under the Actor lock.
   target.admit_unguarded_then(handler,arguments,&mut options,false,64,true,||drop(actors))?
  }else{
   drop(actors);
   target.admit_unguarded(handler,arguments,&mut options,false,0)?
  };
  call.isolated|=options.shared.as_ref().is_some_and(|budget|budget.is_scoped_work());
  if let Some(budget)=scope{call.scope=Some((budget,self.this.clone()));call.isolated=true;}
  call.isolated|=isolated;Ok(call)
 }
 pub(crate) fn spawn(&self,plan:Arc<Plan>,image:Arc<CodeImage>,capacity:usize)->Result<Arc<ScheduledActor>,Error>{
  self.spawn_managed(plan,image,capacity,false,false)
 }
 pub(crate) fn publish_actor_bounded(&self,actor:&Arc<ScheduledActor>)->bool{
  if !self.directory.try_insert_bounded(actor.id,Arc::clone(actor),self.config.max_actors){return false;}
  actor.published_to_directory.store(true,Ordering::Release);
  self.env.trace.record(actor.id,"create",None);
  true
 }
 pub(crate) fn publish_actor(&self,actor:&Arc<ScheduledActor>){
  self.directory.insert(actor.id,Arc::clone(actor));
  actor.published_to_directory.store(true,Ordering::Release);
  self.env.trace.record(actor.id,"create",None);
 }
 pub(crate) fn build_actor(&self,plan:Arc<Plan>,image:Arc<CodeImage>,capacity:usize,fail_stop:bool,isolated:bool)->Result<Arc<ScheduledActor>,Error>{
  self.build_actor_with_memory_limit(plan,image,capacity,fail_stop,isolated,None)
 }
 pub(crate) fn build_actor_with_memory_limit(&self,plan:Arc<Plan>,image:Arc<CodeImage>,capacity:usize,fail_stop:bool,isolated:bool,max_memory_bytes:Option<usize>)->Result<Arc<ScheduledActor>,Error>{
  let actor_type=plan.contract().actor_type_id;
  let defaults=match max_memory_bytes{
   Some(limit)=>{let mut opts=(*self.defaults).clone();opts.max_memory_bytes=limit;Arc::new(opts)}
   None=>Arc::clone(&self.defaults),
  };
  let mut core=Actor::new_shared(plan,image,capacity,defaults).map_err(Error::Actor)?;
  let id=self.directory.alloc_id().ok_or_else(||Error::Actor(invalid("scheduled actor identity exhausted")))?;
  core.track_events(id,Arc::clone(&self.events));
  let mailbox_quota=core.mailbox_quota();
  let init_obs_name=core.observer_name();
  let init_obs_ver=core.code_image().version;
  core.track_output(self.env.local.get().cloned());
  Ok(Arc::new_cyclic(|weak|ScheduledActor{id,owner:self.this.clone(),this:weak.clone(),env:Arc::clone(&self.env),
   mailbox_quota,direct_inbox:crate::mpsc_inbox::MpscInbox::new(0),flat_recycle:crate::cranelift_jit::flat_msg::FlatRecycle::new(),direct_refs:std::sync::OnceLock::new(),last_direct_ref_bytes:AtomicUsize::new(0),direct_read_token:std::sync::atomic::AtomicU64::new(0),direct_read_ready:std::sync::atomic::AtomicU8::new(DIRECT_READ_WAIT),cancel_pending:AtomicBool::new(false),scheduled_atomic:AtomicBool::new(false),closed_atomic:AtomicBool::new(false),has_lifecycle:AtomicBool::new(false),has_pg:AtomicBool::new(false),used_io:AtomicBool::new(false),suspended:AtomicBool::new(false),traced:AtomicBool::new(false),published_to_directory:AtomicBool::new(false),
   obs_name:init_obs_name,obs_version:std::sync::atomic::AtomicU64::new(init_obs_ver),obs_peak_memory_bytes:AtomicUsize::new(0),obs_fuel_used:std::sync::atomic::AtomicU64::new(0),obs_steps:std::sync::atomic::AtomicU64::new(0),obs_max_depth:AtomicUsize::new(0),
   state:CachePadded(Mutex::new(State{core,deferred_host:None,owns_resources:false,flat_pending:Default::default(),process_dict:None,cached_table:None,cached_direct_tcp:None,owned_direct_sockets:None,op_cache:None,staged_batch:None,scheduled:false,wait:None,direct_receive:None,direct_tcp_read:None,last_direct_ref:None,effect:None,partial_write:None,closed:false,stopping:false,exit:None,ready:true,exit_context:None})),actor_type,fail_stop,isolated}))
 }
 pub(crate) fn spawn_managed(&self,plan:Arc<Plan>,image:Arc<CodeImage>,capacity:usize,fail_stop:bool,isolated:bool)->Result<Arc<ScheduledActor>,Error>{
  let actor=self.build_actor(plan,image,capacity,fail_stop,isolated)?;
  let state=self.read_actors();
  if state.closed||self.scheduler.is_stopped(){return Err(Error::Closed);}
  if !self.publish_actor_bounded(&actor){return Err(Error::Full);}
  Ok(actor)
 }
 fn pending(&self)->usize{
  let (actors,lifecycle)={
   let _actors_guard=self.read_actors();let life=self.read_life();
   (self.directory.snapshot_values(),life.pending())
  };
  actors.into_iter().map(|actor|actor.pending()+usize::from(actor.is_closed())).sum::<usize>()
   +lifecycle+self.lifecycle_reports.load(Ordering::Acquire)
 }
 pub(crate) fn validate_actor(&self,id:u64,actor_type:u128)->Result<(),Fault>{
  if self.closed_atomic.load(Ordering::Acquire){return Err(Fault::Cancelled);}
  if self.directory.get(id).is_some_and(|actor|actor.actor_type==actor_type&&!actor.is_closed()){Ok(())}
  else if self.closed_atomic.load(Ordering::Acquire){Err(Fault::Cancelled)}
  else{Err(invalid("stale ActorRef or Actor type mismatch"))}
 }
 pub(crate) fn stop_actor(&self,id:u64,actor_type:u128,caller:u64,context:Options)->Result<(),Fault>{
  if self.closed_atomic.load(Ordering::Acquire){return Err(Fault::Cancelled);}
  let Some(actor)=self.directory.get(id).filter(|actor|actor.actor_type==actor_type&&!actor.is_closed()) else{
   return Err(if self.closed_atomic.load(Ordering::Acquire){Fault::Cancelled}else{invalid("stale ActorRef or Actor type mismatch")});
  };
  if id==caller{actor.stop_after_turn();return Ok(());}
  actor.stop_with_context(ExitReason::Stopped,Some(context));Ok(())
 }
}
impl Drop for Owner{fn drop(&mut self){self.close();}}
/// Attach once per desired Actor group. Drop/shutdown removes owned waits;
/// handles surviving the service cannot admit work after its closure.
#[derive(Clone)]
pub struct Service{owner:Arc<Owner>}
pub mod observer;
pub mod code;
impl Service{
 #[cfg(test)] pub(crate) fn test_owner(&self)->&Arc<Owner>{&self.owner}
 #[cfg(test)] pub(crate) fn test_local_handle(&self)->crate::local_actor::Handle{lock(&self.owner.local).as_ref().unwrap().handle()}
 pub(crate) fn domain(&self)->u64{self.owner.domain()}
 pub fn attach(vm:&Vm,config:Config)->Result<Self,Error>{
  Self::attach_inner(vm,config,None)
 }
 /// Explicitly enable filesystem and raw TCP standard-library effects.
 pub fn attach_with_io(vm:&Vm,config:Config,io:crate::std_io::Config)->Result<Self,Error>{
  let io=crate::std_io::Driver::start(io,config.process.clone(),vm.scheduler_handle().worker_count()).map_err(|error|Error::Io(error.to_string()))?;
  Self::attach_inner(vm,config,Some(io))
 }
 pub fn attach_local(vm:&Vm,config:Config,catalog:Arc<crate::local_actor::Catalog>,mailbox:usize,io:Option<crate::std_io::Config>)->Result<Self,Error>{
  Self::attach_local_with_node(vm,config,catalog,mailbox,io,None)
 }
 pub fn attach_local_with_node(vm:&Vm,mut config:Config,catalog:Arc<crate::local_actor::Catalog>,mailbox:usize,io:Option<crate::std_io::Config>,node:Option<cel_distributed::rpc_node::Node>)->Result<Self,Error>{
  if config.max_actors==0{return Err(Error::InvalidConfig);}
  if config.frame.shared.is_none()&&config.service.is_some(){
   config.frame.shared=Some(Arc::new(crate::owned_async::SharedBudget::service_control(config.frame.max_output_bytes)));
  }
  let service=match io{Some(io)=>Self::attach_with_io(vm,config,io),None=>Self::attach(vm,config)}?;
  let local=crate::local_actor::Driver::start(Arc::downgrade(&service.owner),catalog,mailbox,node)
   .map_err(|error|Error::Io(error.to_string()))?;
  let _=service.owner.env.local.set(local.handle());
  *lock(&service.owner.local)=Some(local);Ok(service)
 }
 /// Administrative use with serialized admission. Install once, while the
 /// group is idle; ownership and lifetime remain with the external Node.
 pub fn attach_node_handle(&self,node:cel_distributed::rpc::Handle)->Result<(),Fault>{
  self.attach_node_inner(node,None)
 }
 /// Bind an exported resident root for incoming remote link exit signals.
 pub fn attach_exported_node_handle(&self,node:cel_distributed::rpc::Handle,root:Arc<ScheduledActor>)->Result<(),Fault>{
  let known=self.owner.remote_link_actor(root.id())?;
  if !Arc::ptr_eq(&known,&root){return Err(invalid("exported root belongs to another Actor group"));}
  self.attach_node_inner(node,Some(root))
 }
 fn attach_node_inner(&self,node:cel_distributed::rpc::Handle,root:Option<Arc<ScheduledActor>>)->Result<(),Fault>{
  if self.pending()!=0{return Err(invalid("Actor group must be idle before attaching a node"));}
  let handle=lock(&self.owner.local).as_ref().map(|driver|driver.handle()).ok_or_else(||invalid("local Actor driver is missing"))?;
  if handle.stats().inflight!=0{return Err(invalid("local Actor control plane must be idle"));}
  handle.attach_node(node,root)
 }
 pub fn bind_node_export(&self,address:cel_distributed::RemoteActor,root:Arc<ScheduledActor>)->Result<(),Fault>{
  if self.pending()!=0{return Err(invalid("Actor group must be idle before export binding"));}
  let known=self.owner.remote_link_actor(root.id())?;
  if !Arc::ptr_eq(&known,&root){return Err(invalid("exported Actor belongs to another group"));}
  let handle=lock(&self.owner.local).as_ref().map(|driver|driver.handle()).ok_or_else(||invalid("local Actor driver is missing"))?;
  if handle.stats().inflight!=0{return Err(invalid("Actor control plane must be idle"));}
  handle.bind_export(address,root)
 }
 fn attach_inner(vm:&Vm,config:Config,io:Option<crate::std_io::Driver>)->Result<Self,Error>{
  if config.max_actors==0||config.frame.cancel.is_some()||
   config.await_timeout<Duration::from_millis(1)||config.await_timeout>Duration::from_secs(86400)||
   config.service.as_ref().is_some_and(|service|service.request_timeout.is_zero()||service.request_timeout>Duration::from_secs(86400)){
   return Err(Error::InvalidConfig);
  }
  // 1 VM = 1 Actor system. Keep VM instance identity for ActorRef fencing.
  let domain=vm.claim_actor_system().map_err(Error::Runtime)?;
  let scheduler=vm.scheduler_handle();
  let wait_capacity=config.max_actors.max(1024);
  let waits=Arc::new(WaitRegistry::new(scheduler.clone(),wait_capacity).map_err(Error::Registry)?);
  let timer_workers=scheduler.worker_count();
  if timer_workers>1{waits.enable_sharded_timers(timer_workers);}
  let process=config.process.clone();
  let concurrent=Arc::new(crate::concurrent::Registry::default());
  let waiters=Arc::clone(&concurrent);
  let timer=TimerDriver::start_with_poll(&waits,config.tick,256,move||{let process_pending=process.poll();let mutex_pending=waiters.poll();process_pending||mutex_pending}).map_err(|error|Error::Clock(error.to_string()))?;
  let exits=Arc::new(Mutex::new(Vec::new()));
  let defaults=Arc::new(config.frame.clone());
  let gate=Arc::new(release::Gate::for_workers(timer_workers));
  if let Some(driver)=io.as_ref(){driver.attach_scheduler(scheduler.clone());scheduler.register_idle_poll(driver.idle_poll_hook());}
  let io_handle=io.as_ref().map(|d|d.handle());
  let events=Arc::new(crate::service_events::Journal::default());
  let env=Arc::new(ActorEnv{trace:events.trace.clone(),code:Default::default(),concurrent:Arc::clone(&concurrent),scheduler:scheduler.clone(),waits:Arc::clone(&waits),exits:Arc::clone(&exits),timeout:config.await_timeout,defaults:Arc::clone(&defaults),io:io_handle,process:config.process.clone(),local:std::sync::OnceLock::new(),gate:Arc::clone(&gate),misc_next:AtomicU64::new(1)});
  let owner=Arc::new_cyclic(|this|Owner{env,concurrent,events,pg:pg::Groups::default(),names:lifecycle::NameRegistry::default(),directory:ActorDirectory::for_workers(timer_workers),exits,this:this.clone(),actors:std::sync::RwLock::new(ActorsState{closed:false}),life:std::sync::RwLock::new(Default::default()),scoped:Mutex::new(ScopedRegistry::default()),
   scheduler,waits,timer:Mutex::new(Some(timer)),defaults,config,io:Mutex::new(io),local:Mutex::new(None),domain,lifecycle_reports:AtomicUsize::new(0),direct_exits:AtomicU64::new(0),closed_atomic:AtomicBool::new(false),gate,idle_reclaim_cursor:AtomicU64::new(0),idle_reclaim_ticks:AtomicU64::new(0),scoped_count:AtomicUsize::new(0)});
  let weak=Arc::downgrade(&owner);
  vm.register_shutdown_hook(move||{if let Some(owner)=weak.upgrade(){owner.close();}}).map_err(Error::Runtime)?;
  Ok(Self{owner})
 }
 pub fn spawn(&self,plan:Arc<Plan>,image:Arc<CodeImage>,capacity:usize)->Result<Arc<ScheduledActor>,Error>{
  let _gate=self.owner.gate.admit(false).map_err(Error::Actor)?;
  self.owner.spawn(plan,image,capacity)
 }
 /// Spawn an Actor with an optional per-Actor memory limit (Erlang-style `max_heap_size`).
 /// `None` leaves memory unrestricted (zero hot-path accounting overhead).
 pub fn spawn_with_memory_limit(&self,plan:Arc<Plan>,image:Arc<CodeImage>,capacity:usize,max_memory_bytes:Option<usize>)->Result<Arc<ScheduledActor>,Error>{
  let _gate=self.owner.gate.admit(false).map_err(Error::Actor)?;
  let actor=self.owner.build_actor_with_memory_limit(plan,image,capacity,false,false,max_memory_bytes)?;
  let state=self.owner.read_actors();
  if state.closed||self.owner.scheduler.is_stopped(){return Err(Error::Closed);}
  if !self.owner.publish_actor_bounded(&actor){return Err(Error::Full);}
  Ok(actor)
 }
 pub fn remove(&self,id:u64)->bool{
  if self.owner.closed_atomic.load(Ordering::Acquire){return false;}
  let Ok(_gate)=self.owner.gate.admit(false)else{return false};
  if let Some(actor)=self.owner.directory.get(id){actor.stop_with_reason(ExitReason::Shutdown);true}else{false}
 }
 pub fn stop(&self,id:u64)->bool{
  if self.owner.closed_atomic.load(Ordering::Acquire){return false;}
  let Ok(_gate)=self.owner.gate.admit(false)else{return false};
  if let Some(actor)=self.owner.directory.get(id){actor.stop_with_reason(ExitReason::Stopped);true}else{false}
 }
 pub fn lifecycle_stats(&self)->LifecycleStats{self.owner.lifecycle_stats()}
 /// MEM-16: Combined Actor lifecycle and shared table memory attribution snapshot.
 pub fn memory_attribution(&self)->DomainMemoryAttribution{
  DomainMemoryAttribution{lifecycle:self.owner.lifecycle_stats(),tables:self.owner.concurrent.memory_attribution(),waits:self.owner.waits.stats()}
 }
 /// Copy the bounded Actor registry, then try individual frames without
 /// blocking a scheduler slice or holding locks across Actors.
 pub fn diagnostics(&self)->Vec<ActorDiagnostic>{
  let actors=self.owner.directory.snapshot_entries_sorted();
  actors.iter().map(|(_,actor)|actor.diagnostic()).collect()
 }
 pub fn enable_events(&self){self.owner.events.enable();}
 pub fn disable_events(&self){self.owner.events.disable();}
 pub fn take_events(&self)->crate::service_events::Batch{self.owner.events.drain()}
 /// Complete exit propagation/restarts before an embedding's idle boundary.
 pub fn maintain(&self){self.owner.reap_stopped();}
 /// Reclaim idle per-Actor caches across live idle Actors in bounded chunks.
 pub fn reclaim_idle_caches(&self,after:Option<u64>,limit:usize)->Option<u64>{
  let page=self.owner.directory.snapshot_page(after,limit);
  let last=page.last().map(|(id,_)|*id);
  for (_,actor) in page{actor.reclaim_idle_caches();}
  last
 }
 pub fn wait_stats(&self)->WaitStats{self.owner.waits.stats()}
 pub fn io_stats(&self)->Option<crate::std_io::Stats>{lock(&self.owner.io).as_ref().map(|io|io.handle().stats())}
 pub fn pending(&self)->usize{self.maintain();self.owner.pending()}
 pub fn local_stats(&self)->Option<crate::local_actor::Stats>{lock(&self.owner.local).as_ref().map(|local|local.handle().stats())}
 pub fn is_idle(&self)->bool{
  self.pending()==0&&lock(&self.owner.local).as_ref().is_none_or(|local|local.handle().inflight()==0)
 }
 pub fn collect_report(&self,report:crate::async_actor::CallReport){if let Some(local)=lock(&self.owner.local).as_ref(){local.handle().collect(report);}}
 pub fn local_report(&self)->Option<crate::async_actor::CallReport>{
  self.owner.flush_actor_stats();
  lock(&self.owner.local).as_ref().map(|local|local.handle().report())
 }
 /// Control-plane use: the embedding serializes request admission and waits
 /// for all logical work to settle before taking/resetting request reports.
 pub fn take_local_report_when_idle(&self)->Result<Option<(crate::async_actor::CallReport,crate::local_actor::Stats)>,Fault>{
  let (actors,lifecycle)={
   let _actors_guard=self.owner.read_actors();let life=self.owner.read_life();
   (self.owner.directory.snapshot_values(),life.pending())
  };
  if lifecycle!=0||self.owner.lifecycle_reports.load(Ordering::Acquire)!=0{
   return Err(invalid("Actor group still has pending work"));
  }
  for actor in actors{
   if actor.is_closed(){return Err(invalid("Actor group still has pending work"));}
   let mut st=lock(&actor.state);
   if actor.pending_locked(&st)!=0{return Err(invalid("Actor group still has pending work"));}
   st.core.flush_unreported_stats();
  }
  if self.owner.closed_atomic.load(Ordering::Acquire){return Ok(None);}
  self.owner.env.local.get().map(|local|local.take_report_when_idle()).transpose()
 }
 /// Single-lock, zero-allocation isolated scalar reply fast path for single-root
 /// resident `Session` embeddings. Guarantees identical idle isolation semantics
 /// to `take_local_report_when_idle()?` followed by `root.try_call_scalar_reply(...)`.
 #[doc(hidden)]
 pub fn try_isolated_root_scalar_reply(
  &self,
  root:&Arc<ScheduledActor>,
  handler:u32,
  arguments:&[Value],
  options:&Options,
 )->Result<Option<(Value,crate::eval::Stats)>,Fault>{
  if self.owner.lifecycle_reports.load(Ordering::Acquire)!=0{
   return Err(invalid("Actor group still has pending work"));
  }
  let single_root={
   let actors_guard=self.owner.read_actors();
   let life=self.owner.read_life();
   if life.pending()!=0||self.owner.lifecycle_reports.load(Ordering::Acquire)!=0{
    return Err(invalid("Actor group still has pending work"));
   }
   !actors_guard.closed&&self.owner.directory.matches_sole(root.id,root)
  };
  if !single_root{
   self.take_local_report_when_idle()?;
   return Ok(root.try_call_scalar_reply(handler,arguments,options));
  }
  if root.is_closed(){
   return Err(invalid("Actor group still has pending work"));
  }
  let Some(_gate)=self.owner.gate.try_fast_ticket() else{
   self.take_local_report_when_idle()?;
   return Ok(None);
  };
  let completed={
   let mut state=lock(&root.state);
   if root.pending_locked(&state)!=0{
    return Err(invalid("Actor group still has pending work"));
   }
   state.core.flush_unreported_stats();
   if self.owner.closed_atomic.load(Ordering::Acquire){
    return Ok(None);
   }
   if let Some(local)=self.owner.env.local.get(){
    local.take_report_when_idle()?;
   }
   if state.closed||state.stopping||!state.ready||state.scheduled
    ||root.env.process.requested()||state.wait.is_some()||state.direct_receive.is_some()||state.direct_tcp_read.is_some()
    ||root.scheduled_atomic.load(Ordering::Acquire)
    ||!self.owner.directory.matches_sole(root.id,root)
    ||!unsafe{root.direct_inbox.is_empty_consumer()}{
    None
   }else{
    state.core.try_inline_scalar_reply(handler,arguments,options)
   }
  };
  if completed.is_some(){
   root.env.trace.record(root.id,"admit",Some(handler));
   root.env.trace.record(root.id,"complete",Some(handler));
  }
  Ok(completed)
 }
 pub fn install_shell_catalog(&self,catalog:Arc<crate::local_actor::Catalog>,output_limit:usize,
  deadline:Instant,cancel:Option<Arc<AtomicBool>>)->Result<(),Fault>{
  let local=lock(&self.owner.local).as_ref().ok_or_else(||invalid("local Actor driver is not attached"))?.handle();
  local.install_shell_catalog(catalog,output_limit,deadline,cancel)
 }
 pub fn shell_actor_types(&self)->Vec<String>{
  let local=lock(&self.owner.local).as_ref().map(|driver|driver.handle());
  local.map_or_else(Vec::new,|local|local.catalog_lock().plans().keys().cloned().collect())
 }
 pub fn align_shell_member_ids(&self,program:&mut celc_parser::Program){
  if let Some(local)=lock(&self.owner.local).as_ref().map(|driver|driver.handle()){
   local.catalog_lock().align_member_ids(program);
  }
 }
 pub fn take_shell_report(&self)->Option<crate::async_actor::CallReport>{
  self.owner.flush_actor_stats();
  lock(&self.owner.local).as_ref().map(|local|local.handle().take_shell_report())
 }
 pub fn cancel_request(&self,budget:&Arc<crate::owned_async::SharedBudget>){
  self.owner.cancel_request(budget);
 }
}
impl Owner{
 pub(crate) fn cancel_request(&self,budget:&Arc<crate::owned_async::SharedBudget>){
  budget.fail(Fault::Cancelled);
  self.cancel_lifecycle_request(budget);
  for id in budget.take_actors(){
   if let Some(actor)=self.directory.get(id){actor.cancel_request(budget);}
  }
 }
}
impl Service{
 pub fn shutdown_local_report(&self,root:crate::async_actor::CallReport)->Option<(crate::async_actor::CallReport,crate::local_actor::Stats)>{
  let handle=lock(&self.owner.local).as_ref().map(|local|local.handle())?;
  handle.collect(root);self.owner.close();Some((handle.report(),handle.stats()))
 }
 pub fn shutdown(&self){self.owner.close();}
}
fn direct_reply_bytes(res:&Result<Option<Value>,Fault>)->usize{
 match res{
  Ok(Some(v))=>crate::eval::logical_value_bytes(v).unwrap_or(0),
  _=>0,
 }
}
struct DirectRefEntry{
 actor_type:u128,
 handler:u32,
 result:Option<(Result<Option<Value>,Fault>,Instant)>,
 reply_bytes:usize,
 waiting:bool,
 cancel:Arc<AtomicBool>,
 target:Weak<ScheduledActor>,
}
impl DirectRefEntry{
 // Called by the caller's worker. Never acquire the target's execution
 // lock here: two mutually requesting Actors could otherwise deadlock.
 fn cancel(self){
  if self.result.is_none(){
   self.cancel.store(true,Ordering::Release);
   if let Some(target)=self.target.upgrade(){target.signal_direct_cancel();}
  }
 }
}
#[derive(Default)]
struct DirectRefBox{
 entries:HashMap<cel_mailbox::Reference,DirectRefEntry>,
 reply_bytes:usize,
}
impl DirectRefBox{
 #[inline]
 fn check_entry_budget(&self)->Result<(),Fault>{
  if self.entries.len()>=crate::hw_limits::direct_ref_max_entries(){
   return Err(Fault::MemoryExceeded);
  }
  Ok(())
 }
 fn store_reply(&mut self,reference:&cel_mailbox::Reference,res:Result<Option<Value>,Fault>,arrived:Instant,inline_bytes:usize)->bool{
  let Some(entry)=self.entries.get_mut(reference) else{return false;};
  let bytes=direct_reply_bytes(&res);
  let base=self.reply_bytes.saturating_sub(entry.reply_bytes);
  if base.saturating_add(inline_bytes).saturating_add(bytes)>crate::hw_limits::direct_ref_max_bytes(){
   self.reply_bytes=base;
   entry.reply_bytes=0;
   entry.result=Some((Err(Fault::MemoryExceeded),arrived));
   return entry.waiting;
  }
  self.reply_bytes=base.saturating_add(bytes);
  entry.reply_bytes=bytes;
  entry.result=Some((res,arrived));
  entry.waiting
 }
 fn insert_completed(&mut self,old:CompletedDirectRef){
  let prev_bytes=self.entries.get(&old.reference).map_or(0,|e|e.reply_bytes);
  let base=self.reply_bytes.saturating_sub(prev_bytes);
  let (result,reply_bytes)=if base.saturating_add(old.reply_bytes)>crate::hw_limits::direct_ref_max_bytes(){
   (Err(Fault::MemoryExceeded),0)
  }else{
   (old.result,old.reply_bytes)
  };
  self.reply_bytes=base.saturating_add(reply_bytes);
  self.entries.insert(old.reference,DirectRefEntry{
   actor_type:old.actor_type,handler:old.handler,
   result:Some((result,old.arrived.unwrap_or_else(Instant::now))),reply_bytes,waiting:false,
   cancel:Arc::new(AtomicBool::new(false)),target:Weak::new(),
  });
 }
 fn remove_entry(&mut self,reference:&cel_mailbox::Reference)->Option<DirectRefEntry>{
  let entry=self.entries.remove(reference)?;
  self.reply_bytes=self.reply_bytes.saturating_sub(entry.reply_bytes);
  if self.entries.is_empty()&&self.entries.capacity()>64{self.entries.shrink_to(16);}
  Some(entry)
 }
 fn drain_all(&mut self)->Vec<DirectRefEntry>{
  self.reply_bytes=0;
  let out=self.entries.drain().map(|(_,entry)|entry).collect();
  if self.entries.capacity()>64{self.entries.shrink_to(0);}
  out
 }
}
struct DirectReceiveWait{
 reference:cel_mailbox::Reference,
 actor_type:u128,
 handler:u32,
 unwrap:bool,
 deadline:Instant,
 await_ticket:AwaitTicket,
 timer:Option<WaitTicket>,
}
fn parse_ref_value(value:&Value)->Result<cel_mailbox::Reference,Fault>{
 let Value::Record(parts)=value else{return Err(invalid("Ref carrier is missing"));};
 let [Value::U64(a),Value::U64(b),Value::U64(serial)]=parts.as_slice() else{return Err(invalid("invalid Ref carrier"));};
 cel_mailbox::Reference::from_parts([*a,*b,*serial]).map_err(|_|invalid("invalid Ref identity"))
}
fn format_direct_receive_reply(res:Result<Option<Value>,Fault>,unwrap:bool)->Result<Option<Value>,Fault>{
 match res{
  Ok(Some(v))=>{
   if unwrap{Ok(Some(v))}else{Ok(Some(Value::Ok(Box::new(Value::Some(Box::new(v))))))}
  }
  Ok(None)=>{
   let msg="local reply missing value";
   if unwrap{Err(invalid(msg))}else{Ok(Some(Value::Err(Box::new(Value::Text(msg.into())))))}
  }
  Err(fault)=>{
   let mut text=format!("{fault:?}");
   if text.len()>512{
    let mut end=512;
    while end>0&&!text.is_char_boundary(end){end-=1;}
    text.truncate(end);
   }
   if unwrap{Err(invalid(format!("select branch failed: {text}")))}else{Ok(Some(Value::Err(Box::new(Value::Text(text)))))}
  }
 }
}
struct CompletedDirectRef{
 reference:cel_mailbox::Reference,
 actor_type:u128,
 handler:u32,
 result:Result<Option<Value>,Fault>,
 reply_bytes:usize,
 arrived:Option<Instant>,
}
enum DirectStopOutcome{StoppedDirect,StoppedQueued,AlreadyClosed,BusyFallback}
enum LocalRequestResult{
 Completed(Result<Option<Value>,Fault>),
 Queued,
 BusyFallback,
}
// The slow effect already owns a Vec whose first value is the ActorRef;
// the inline path only owns the payload. Preserve both forms on a busy
// target, and materialize a Vec only when queueing a callback.
enum LocalRequestPayload<'a>{
 Inline(&'a mut crate::owned_async::DirectArgs),
 BorrowedOne(&'a Value),
 Effect(&'a mut Vec<Value>),
}
impl LocalRequestPayload<'_>{
 fn values(&self)->&[Value]{
  match self{
   Self::Inline(args)=>args.as_slice(),
   Self::BorrowedOne(v)=>std::slice::from_ref(*v),
   Self::Effect(args)=>&args[1..],
  }
 }
 fn take(&mut self)->Vec<Value>{
  match self{
   Self::Inline(args)=>std::mem::replace(*args,crate::owned_async::DirectArgs::Empty).into_vec(),
   Self::BorrowedOne(v)=>vec![(*v).clone()],
   Self::Effect(args)=>args.drain(1..).collect(),
  }
 }
 fn restore(&mut self,values:Vec<Value>){
  match self{
   Self::Inline(args)=>**args=crate::owned_async::DirectArgs::from_vec(values),
   Self::BorrowedOne(_)=>{ /* take() cloned the borrowed value; nothing was drained */ }
   Self::Effect(args)=>args.extend(values),
  }
 }
}
struct Slot{ticket:WaitTicket,await_ticket:AwaitTicket,source:WaitSource,business_io:bool,result:Option<Arc<ValueShape>>,image:Arc<CodeImage>}
#[inline]
fn is_parkable_wait(source:WaitSource,business_io:bool)->bool{
 !matches!(source,WaitSource::Io(_))&&!business_io
}
impl Slot{
 #[inline]
 pub(super) fn is_parkable_control_wait(&self)->bool{
  is_parkable_wait(self.source,self.business_io)
 }
}
const DIRECT_READ_WAIT:u8=0;
const DIRECT_READ_READABLE:u8=1;
const DIRECT_READ_FALLBACK:u8=2;
const DIRECT_READ_TIMED_OUT:u8=3;

#[inline]
fn encode_direct_read_token(invocation:u64,ordinal:u64)->u64{
 let mixed=invocation.wrapping_mul(0x9E37_79B9_7F4A_7C15)^ordinal.rotate_left(32);
 if mixed==0{1}else{mixed}
}

struct ActorDirectReadHook(std::sync::Weak<ScheduledActor>);
impl ActorDirectReadHook{
 #[inline]
 fn notify_direct_io(&self,ticket:cel_net::sockets::DirectReadTicket,timed_out:bool,ready:bool){
  let Some(actor)=self.0.upgrade() else{return;};
  let expected=encode_direct_read_token(ticket.invocation,ticket.ordinal);
  if actor.direct_read_token.load(Ordering::Acquire)!=expected{return;}
  let code=if timed_out{DIRECT_READ_TIMED_OUT}
   else if ready{DIRECT_READ_READABLE}
   else{DIRECT_READ_FALLBACK};
  let _=actor.direct_read_ready.compare_exchange(DIRECT_READ_WAIT,code,Ordering::SeqCst,Ordering::Relaxed);
  if actor.direct_read_token.load(Ordering::Acquire)==expected&&!actor.suspended.load(Ordering::Acquire){
   actor.schedule_atomic();
  }
 }
}
impl cel_net::sockets::DirectReadHook for ActorDirectReadHook{
 fn on_direct_read(&self,ticket:cel_net::sockets::DirectReadTicket,timed_out:bool,readable:bool){
  self.notify_direct_io(ticket,timed_out,readable);
 }
 fn on_direct_write(&self,ticket:cel_net::sockets::DirectReadTicket,timed_out:bool,writable:bool){
  self.notify_direct_io(ticket,timed_out,writable);
 }
}
#[inline]
fn to_direct_read_ticket(t:AwaitTicket)->cel_net::sockets::DirectReadTicket{
 cel_net::sockets::DirectReadTicket{invocation:t.invocation(),ordinal:t.ordinal()}
}
fn tcp_read_result_shape()->Arc<celc_mir::sum_layout::ValueShape>{
 static SHAPE:std::sync::OnceLock<Arc<celc_mir::sum_layout::ValueShape>>=std::sync::OnceLock::new();
 Arc::clone(SHAPE.get_or_init(||Arc::new(celc_mir::sum_layout::ValueShape::Result(
  Box::new(celc_mir::sum_layout::ValueShape::Binary),
  Box::new(celc_mir::sum_layout::ValueShape::HeapText),
 ))))
}
fn tcp_write_result_shape()->Arc<celc_mir::sum_layout::ValueShape>{
 static SHAPE:std::sync::OnceLock<Arc<celc_mir::sum_layout::ValueShape>>=std::sync::OnceLock::new();
 Arc::clone(SHAPE.get_or_init(||Arc::new(celc_mir::sum_layout::ValueShape::Result(
  Box::new(celc_mir::sum_layout::ValueShape::U64),
  Box::new(celc_mir::sum_layout::ValueShape::HeapText),
 ))))
}
fn tcp_opt_binary_result_shape()->Arc<celc_mir::sum_layout::ValueShape>{
 static SHAPE:std::sync::OnceLock<Arc<celc_mir::sum_layout::ValueShape>>=std::sync::OnceLock::new();
 Arc::clone(SHAPE.get_or_init(||Arc::new(celc_mir::sum_layout::ValueShape::Result(
  Box::new(celc_mir::sum_layout::ValueShape::Option(Box::new(celc_mir::sum_layout::ValueShape::Binary))),
  Box::new(celc_mir::sum_layout::ValueShape::HeapText),
 ))))
}
fn direct_mode_ok_reply(mode:&cel_net::sockets::DirectReadMode,opt:Option<Vec<u8>>)->crate::cranelift_jit::fiber::FiberIoReply{
 match mode{
  cel_net::sockets::DirectReadMode::Exact=>{
   let bytes=opt.unwrap_or_default();
   crate::cranelift_jit::fiber::FiberIoReply::DirectBytesRes(Ok(celc_mir::sum_layout::SharedBytes::from_vec(bytes)))
  }
  cel_net::sockets::DirectReadMode::Line|cel_net::sockets::DirectReadMode::Until(_)=>{
   crate::cranelift_jit::fiber::FiberIoReply::DirectOptBytes(Ok(opt.map(celc_mir::sum_layout::SharedBytes::from_vec)))
  }
 }
}
fn direct_mode_err_msg(err:std::io::Error)->String{
 err.to_string().chars().take(1024).collect()
}
fn direct_mode_err_reply(mode:&cel_net::sockets::DirectReadMode,err:std::io::Error)->crate::cranelift_jit::fiber::FiberIoReply{
 let msg=direct_mode_err_msg(err);
 match mode{
  cel_net::sockets::DirectReadMode::Exact=>crate::cranelift_jit::fiber::FiberIoReply::DirectBytesRes(Err(msg)),
  cel_net::sockets::DirectReadMode::Line|cel_net::sockets::DirectReadMode::Until(_)=>crate::cranelift_jit::fiber::FiberIoReply::DirectOptBytes(Err(msg)),
 }
}
struct DirectTcpModeWait{
 direct:Arc<cel_net::sockets::DirectTcp>,
 mode:cel_net::sockets::DirectReadMode,
 limit:usize,
 bytes:Vec<u8>,
}
struct DirectTcpWriteWait{
 direct:Arc<cel_net::sockets::DirectTcp>,
 bytes:celc_mir::sum_layout::SharedBytes,
 offset:usize,
 max_bytes:usize,
}
struct DirectTcpAcceptWait{
 listener:Arc<cel_net::sockets::DirectListener>,
 observes_shutdown:bool,
}
struct DirectUdpRecvWait{
 udp:Arc<cel_net::sockets::DirectUdp>,
 limit:usize,
 requested:u64,
}
#[cfg(target_os="linux")]
struct DirectWsRecvWait{
 session:Arc<crate::std_io::DirectWsSession>,
}
#[cfg(target_os="linux")]
fn ws_recv_result_shape()->&'static ValueShape{
 static SHAPE:std::sync::OnceLock<ValueShape>=std::sync::OnceLock::new();
 SHAPE.get_or_init(||ValueShape::Result(
  Box::new(ValueShape::Vector(Box::new(ValueShape::Binary))),
  Box::new(ValueShape::HeapText),
 ))
}
fn ws_send_result_shape()->&'static ValueShape{
 static SHAPE:std::sync::OnceLock<ValueShape>=std::sync::OnceLock::new();
 SHAPE.get_or_init(||ValueShape::Result(
  Box::new(ValueShape::Bool),
  Box::new(ValueShape::HeapText),
 ))
}
fn udp_recv_result_shape()->&'static ValueShape{
 static SHAPE:std::sync::OnceLock<ValueShape>=std::sync::OnceLock::new();
 SHAPE.get_or_init(||ValueShape::Result(
  Box::new(ValueShape::tuple([ValueShape::HeapText,ValueShape::U64,ValueShape::Binary])),
  Box::new(ValueShape::HeapText),
 ))
}
fn udp_send_result_shape()->&'static ValueShape{
 static SHAPE:std::sync::OnceLock<ValueShape>=std::sync::OnceLock::new();
 SHAPE.get_or_init(||ValueShape::Result(
  Box::new(ValueShape::U64),
  Box::new(ValueShape::HeapText),
 ))
}
enum DirectTcpReadKind{
 Raw{direct:Arc<cel_net::sockets::DirectTcp>,limit:usize},
 Mode(Box<DirectTcpModeWait>),
 Write(Box<DirectTcpWriteWait>),
 Connect(Arc<cel_net::sockets::DirectTcp>),
 Accept(Box<DirectTcpAcceptWait>),
 Protocol(Arc<crate::std_io::DirectProtoSlot>),
 UdpRecv(Box<DirectUdpRecvWait>),
 #[cfg(target_os="linux")]
 WsRecv(Box<DirectWsRecvWait>),
}
struct DirectTcpReadWait{
 await_ticket:AwaitTicket,
 handle:u64,
 deadline:Option<Instant>,
 kind:DirectTcpReadKind,
}
#[allow(clippy::box_collection)]
struct State{core:Actor,deferred_host:Option<Box<BTreeMap<u64,crate::async_actor::Queued>>>,owns_resources:bool,flat_pending:crate::cranelift_jit::flat_msg::FlatPendingReturn,process_dict:Option<Box<crate::process_dict::Dictionary>>,cached_table:Option<crate::concurrent::TableSlot>,cached_direct_tcp:Option<(u64,Arc<cel_net::sockets::DirectTcp>)>,owned_direct_sockets:Option<Box<Vec<u64>>>,op_cache:Option<Box<InlineOpCache>>,staged_batch:Option<Box<StagedDirectBatch>>,scheduled:bool,wait:Option<Box<Slot>>,direct_receive:Option<Box<DirectReceiveWait>>,direct_tcp_read:Option<Box<DirectTcpReadWait>>,last_direct_ref:Option<Box<CompletedDirectRef>>,effect:Option<Box<AwaitRequest>>,partial_write:Option<Box<cel_net::sockets::PartialWrite>>,closed:bool,stopping:bool,exit:Option<Box<ExitReason>>,ready:bool,exit_context:Option<Box<Options>>}
fn adaptive_shards() -> usize {
 let workers = cel_memory::topology::scheduler_count();
 if workers <= 1 {
  1
 } else {
  cel_memory::topology::shards_for_workers(workers, 2, 8)
 }
}
#[repr(align(64))]
struct CachePadded<T>(T);
impl<T> std::ops::Deref for CachePadded<T>{
 type Target=T;
 #[inline]
 fn deref(&self)->&T{&self.0}
}

const COMP_EMPTY:u8=0;
const COMP_WAITING:u8=1;
const COMP_READY:u8=2;
struct CompletionSlot{
 state:std::sync::atomic::AtomicU8,
 waiter:Mutex<Option<std::thread::Thread>>,
 result:std::cell::UnsafeCell<Option<Result<Option<Value>,Fault>>>,
}
unsafe impl Send for CompletionSlot{}
unsafe impl Sync for CompletionSlot{}
thread_local!{
 static COMPLETION_SLOT_POOL:std::cell::RefCell<Option<Arc<CompletionSlot>>>=const{std::cell::RefCell::new(None)};
}
impl CompletionSlot{
 #[inline]
 fn acquire()->Arc<Self>{
  COMPLETION_SLOT_POOL.with(|cell|{
   if let Some(slot)=cell.borrow_mut().take(){
    if Arc::strong_count(&slot)==1{
     slot.state.store(COMP_EMPTY,Ordering::Relaxed);
     *lock(&slot.waiter)=None;
     unsafe{*slot.result.get()=None;}
     return slot;
    }
   }
   Arc::new(Self{
    state:std::sync::atomic::AtomicU8::new(COMP_EMPTY),
    waiter:Mutex::new(None),
    result:std::cell::UnsafeCell::new(None),
   })
  })
 }
 #[inline]
 fn release(slot:Arc<Self>){
  if Arc::strong_count(&slot)==1{
   let _=COMPLETION_SLOT_POOL.try_with(|cell|{
    let mut guard=cell.borrow_mut();
    if guard.is_none(){*guard=Some(slot);}
   });
  }
 }
 #[inline]
 fn complete(&self,res:Result<Option<Value>,Fault>){
  unsafe{*self.result.get()=Some(res);}
  let prev=self.state.swap(COMP_READY,Ordering::AcqRel);
  if prev==COMP_WAITING{
   if let Some(t)=lock(&self.waiter).take(){
    t.unpark();
   }
  }
 }
 fn wait_timeout(&self,timeout:Duration)->Option<Result<Option<Value>,Fault>>{
  for _ in 0..64{
   if self.state.load(Ordering::Acquire)==COMP_READY{
    return unsafe{(*self.result.get()).take()};
   }
   std::hint::spin_loop();
  }
  if !timeout.is_zero(){
   for _ in 0..4{
    std::thread::yield_now();
    if self.state.load(Ordering::Acquire)==COMP_READY{
     return unsafe{(*self.result.get()).take()};
    }
   }
  }
  let deadline=Instant::now()+timeout;
  {
   let mut w=lock(&self.waiter);
   *w=Some(std::thread::current());
  }
  if self.state.compare_exchange(COMP_EMPTY,COMP_WAITING,Ordering::AcqRel,Ordering::Acquire).is_err(){
   return unsafe{(*self.result.get()).take()};
  }
  loop{
   if self.state.load(Ordering::Acquire)==COMP_READY{
    return unsafe{(*self.result.get()).take()};
   }
   let now=Instant::now();
   if now>=deadline{
    *lock(&self.waiter)=None;
    if self.state.load(Ordering::Acquire)==COMP_READY{
     return unsafe{(*self.result.get()).take()};
    }
    return None;
   }
   std::thread::park_timeout(deadline-now);
  }
 }
}

thread_local!{
 static UDP_LAST_SEND_IP:std::cell::RefCell<([u8;48],u8,std::net::IpAddr)>=const{
  std::cell::RefCell::new(([0u8;48],0,std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED)))
 };
 static UDP_LAST_RECV_IP:std::cell::RefCell<Option<(std::net::IpAddr,String)>>=const{
  std::cell::RefCell::new(None)
 };
}
#[inline]
fn parse_udp_ip_cached(ip:&str)->Result<std::net::IpAddr,std::net::AddrParseError>{
 let bytes=ip.as_bytes();
 if bytes.len()<=48{
  if let Ok(Some(addr))=UDP_LAST_SEND_IP.try_with(|cell|{
   let guard=cell.borrow();
   let len=guard.1 as usize;
   (len==bytes.len()&&&guard.0[..len]==bytes).then_some(guard.2)
  }){
   return Ok(addr);
  }
 }
 let parsed=ip.parse::<std::net::IpAddr>()?;
 if bytes.len()<=48{
  let _=UDP_LAST_SEND_IP.try_with(|cell|{
   let mut guard=cell.borrow_mut();
   guard.0[..bytes.len()].copy_from_slice(bytes);
   guard.1=bytes.len() as u8;
   guard.2=parsed;
  });
 }
 Ok(parsed)
}
#[inline]
fn format_udp_ip_cached(ip:std::net::IpAddr)->String{
 if let Ok(Some(s))=UDP_LAST_RECV_IP.try_with(|cell|{
  let guard=cell.borrow();
  guard.as_ref().and_then(|(cached,text)|(*cached==ip).then(||text.clone()))
 }){
  return s;
 }
 let text=ip.to_string();
 let _=UDP_LAST_RECV_IP.try_with(|cell|{
  *cell.borrow_mut()=Some((ip,text.clone()));
 });
 text
}
pub struct ScheduledActor{
 id:u64,owner:Weak<Owner>,this:Weak<Self>,env:Arc<ActorEnv>,
 mailbox_quota:Option<Arc<MailboxQuota>>,
 direct_inbox:crate::mpsc_inbox::MpscInbox<Ingress>,
 flat_recycle:crate::cranelift_jit::flat_msg::FlatRecycle,
 direct_refs:std::sync::OnceLock<Arc<Mutex<DirectRefBox>>>,
 last_direct_ref_bytes:AtomicUsize,
 direct_read_token:std::sync::atomic::AtomicU64,
 direct_read_ready:std::sync::atomic::AtomicU8,
 cancel_pending:AtomicBool,
 scheduled_atomic:AtomicBool,
 closed_atomic:AtomicBool,
 has_lifecycle:AtomicBool,
 has_pg:AtomicBool,
 used_io:AtomicBool,
 suspended:AtomicBool,
 traced:AtomicBool,
 published_to_directory:AtomicBool,
 pub(crate) obs_name:Arc<str>,
 pub(crate) obs_version:std::sync::atomic::AtomicU64,
 pub(crate) obs_peak_memory_bytes:AtomicUsize,
 pub(crate) obs_fuel_used:std::sync::atomic::AtomicU64,
 pub(crate) obs_steps:std::sync::atomic::AtomicU64,
 pub(crate) obs_max_depth:AtomicUsize,
 pub(crate) actor_type:u128,
 fail_stop:bool,
 isolated:bool,
 state:CachePadded<Mutex<State>>,
}
const _: () = assert!(std::mem::size_of::<ScheduledActor>() <= 1024);
#[doc(hidden)]
pub struct LocalCall{
 invocation:crate::async_actor::LocalInvocation,cancel:Arc<AtomicBool>,actor:Weak<ScheduledActor>,
 scope:Option<(Arc<crate::owned_async::SharedBudget>,Weak<Owner>)>,
 control:bool,
}
impl LocalCall{
 pub fn receiver(&self)->&crate::ReplySlot<Result<Option<Value>,Fault>>{&self.invocation.receiver}
 pub fn report(&self)->crate::async_actor::CallReport{self.invocation.report()}
 pub(crate) fn service_control(&self)->bool{self.control}
 pub(crate) fn finish_scope(&self){
  if let Some((budget,owner))=&self.scope{
   budget.fail(Fault::Cancelled);
   if let Some(owner)=owner.upgrade(){Service{owner}.cancel_request(budget);}
  }
 }
 pub fn cancel(&self){
  self.finish_scope();
  self.cancel.store(true,Ordering::Release);
  if let Some(actor)=self.actor.upgrade(){actor.cancel(&self.cancel);}
 }
}
/// Dropping a call handle does not undo an admitted operation. Use cancel()
/// to synchronously retire a queued or parked call and wake later messages.
pub struct Call{
 invocation:crate::async_actor::Invocation,cancel:Option<Arc<AtomicBool>>,actor:Weak<ScheduledActor>,isolated:bool,
 scope:Option<(Arc<crate::owned_async::SharedBudget>,Weak<Owner>)>,
 control:bool,
}
impl Call{
 pub fn receiver(&self)->&crate::ReplySlot<Result<WireValue,Fault>>{&self.invocation.receiver}
 pub fn into_receiver(self)->ReplyReceiver{ReplyReceiver{receiver:self.invocation.receiver}}
 /// Stable per-call data, published before its terminal reply. Later mailbox
 /// turns cannot replace this invocation's output or execution statistics.
 pub fn report(&self)->crate::async_actor::CallReport{self.invocation.report()}
 pub(crate) fn failure_isolated(&self)->bool{self.isolated}
 pub(crate) fn service_control(&self)->bool{self.control}
 pub(crate) fn finish_scope(&self){
  if let Some((budget,owner))=&self.scope{
   budget.fail(Fault::Cancelled);
   if let Some(owner)=owner.upgrade(){Service{owner}.cancel_request(budget);}
  }
 }
 pub fn cancel(&self){
  self.finish_scope();
  if let Some(cancel)=&self.cancel{
   cancel.store(true,Ordering::Release);
   if let Some(actor)=self.actor.upgrade(){actor.cancel(cancel);}
  }
 }
}
pub struct ReplyReceiver{receiver:crate::ReplySlot<Result<WireValue,Fault>>}
impl ReplyReceiver{
 pub fn recv(&self)->Result<Result<WireValue,Fault>,mpsc::RecvError>{self.receiver.recv()}
 pub fn recv_timeout(&self,timeout:Duration)->Result<Result<WireValue,Fault>,mpsc::RecvTimeoutError>{self.receiver.recv_timeout(timeout)}
 pub fn try_recv(&self)->Result<Result<WireValue,Fault>,mpsc::TryRecvError>{self.receiver.try_recv()}
 pub fn iter(&self)->crate::completion_slot::ReplyIter<'_,Result<WireValue,Fault>>{self.receiver.iter()}
 pub fn try_iter(&self)->crate::completion_slot::ReplyTryIter<'_,Result<WireValue,Fault>>{self.receiver.try_iter()}
}
// Registry notifications enqueue only this weak, generation-fenced proxy.
// The Actor itself owns exactly one queued/running token, including yields.
struct WakeActor{actor:Weak<ScheduledActor>,ticket:AwaitTicket,run_ready:bool}
impl Runnable for WakeActor{
 fn run(&self,budget:usize)->bool{
  let Some(actor)=self.actor.upgrade()else{return false;};
  let mut state=lock(&actor.state);
  if !state.wait.as_ref().is_some_and(|slot|slot.await_ticket==self.ticket)
   &&!state.direct_receive.as_ref().is_some_and(|slot|slot.await_ticket==self.ticket){return false;}
  if !self.run_ready{actor.schedule(&mut state);return false;}
  if state.closed||state.scheduled||actor.suspended.load(Ordering::Acquire){return false;}
  if actor.scheduled_atomic.swap(true,Ordering::AcqRel){return false;}
  state.scheduled=true;
  // This notification already runs on a scheduler worker. Use the
  // Actor's ordinary token and slice instead of enqueuing it a second time.
  actor.env.trace.record(actor.id,"schedule",None);
  match std::panic::catch_unwind(std::panic::AssertUnwindSafe(||{
   actor.drive_locked(&mut state,budget)
  })){
   Ok((again,notify_local))=>{
    if again&&!actor.env.scheduler.enqueue(Arc::clone(&actor) as Arc<dyn Runnable>){
     actor.close_locked(&mut state);
    }
    drop(state);
    if notify_local{actor.wake_local();}
   }
   Err(payload)=>{
    state.scheduled=false;
    actor.scheduled_atomic.store(false,Ordering::SeqCst);
    actor.close_locked(&mut state);
    drop(state);
    actor.wake_local();
    std::panic::resume_unwind(payload);
   }
  }
  false
 }
}
impl ScheduledActor{
 fn diagnostic(&self)->ActorDiagnostic{
  match self.state.try_lock(){
   Ok(state)=>self.diagnostic_locked(Some(&state),true),
   Err(std::sync::TryLockError::Poisoned(error))=>self.diagnostic_locked(Some(&error.into_inner()),true),
   Err(std::sync::TryLockError::WouldBlock)=>self.diagnostic_locked(None,true),
  }
 }
 fn diagnostic_locked(&self,state:Option<&State>,include_stack:bool)->ActorDiagnostic{
  let mut diagnostic=ActorDiagnostic{directory_hash:None,turn_id:None,id:self.id,actor_type:self.actor_type,status:"busy",pending:None,handler:None,code_version:None,schema_version:None,release:None,deadline_ms:None,stack:vec![]};
  let Some(state)=state else{return diagnostic};
  let pending=self.pending_locked(state);
  let image=state.core.code_image();let(handler,stack)=state.core.diagnostic_stack(include_stack);
  diagnostic.status=if state.closed{"closed"}else if !state.ready{"starting"}else if state.stopping{"stopping"}else if state.wait.is_some()||state.direct_receive.is_some()||state.direct_tcp_read.is_some(){"waiting"}else if pending>0{"runnable"}else{"idle"};
  diagnostic.pending=Some(pending);diagnostic.handler=handler;diagnostic.stack=stack;
  diagnostic.turn_id=state.core.current_turn_id();
  diagnostic.directory_hash=Some(state.core.contract().directory_hash);
  diagnostic.code_version=Some(image.version);diagnostic.schema_version=Some(image.state_schema);diagnostic.release=Some(image.release_id);
  diagnostic.deadline_ms=state.core.current_deadline().map(|at|at.saturating_duration_since(Instant::now()).as_millis().min(u64::MAX as u128)as u64);diagnostic
 }
 pub(crate) fn admit_tcp_event(&self,handler:u32,arguments:Vec<Value>,options:Options)->Result<Call,Rejected>{
  let Some(owner)=self.owner.upgrade() else{return Err(Rejected{fault:Fault::Cancelled,arguments});};
  owner.admit_message(self.id,self.actor_type,handler,arguments,options,false,false)
 }
 pub(crate) fn tcp_event_handler(&self)->Option<u32>{
  let state=lock(&self.state);
  let handler=state.core.contract().handlers.iter().find(|h|h.name=="TcpEvent")?;
  let [socket,kind,data]=handler.arguments.as_slice() else{return None};
  (socket.shape==ValueShape::U64 && kind.shape==ValueShape::U64 && data.shape==ValueShape::Binary && handler.output.is_none()).then_some(handler.id)
 }
 pub fn id(&self)->u64{self.id}
 /// Globally unique non-zero export owner token combining the VM domain and local actor ID,
 /// preventing owner collisions when multiple `Service`/`Pool` instances share one RPC node.
 pub fn export_owner_id(&self)->u64{
  let domain=self.owner.upgrade().map_or(0,|owner|owner.domain());
  ((domain&0xFFFF_FFFF)<<32)|(self.id&0xFFFF_FFFF)
 }
 pub fn snapshot(&self)->(u64,WireValue){let mut state=lock(&self.state);state.core.flush_hot_state();state.core.snapshot()}
 #[inline]
 fn sync_obs_telemetry(&self,core:&Actor){
  let st=core.statistics();
  self.obs_peak_memory_bytes.store(st.peak_memory_bytes,Ordering::Relaxed);
  self.obs_fuel_used.store(st.fuel_used,Ordering::Relaxed);
  self.obs_steps.store(st.steps,Ordering::Relaxed);
  self.obs_max_depth.store(st.max_depth,Ordering::Relaxed);
  self.obs_version.store(core.code_image().version,Ordering::Relaxed);
 }
 #[cfg(test)]
 pub(crate) fn with_locked_state_for_observer_test<R>(&self,f:impl FnOnce()->R)->R{let _g=lock(&self.state);f()}
 pub fn pending(&self)->usize{
  if self.closed_atomic.load(Ordering::Acquire){return 0;}
  if let Some(quota)=&self.mailbox_quota{return quota.count();}
  self.pending_locked(&lock(&self.state))
 }
 fn pending_locked(&self,state:&State)->usize{
  self.mailbox_quota.as_ref().map_or_else(||{
   // The state guard serializes the inbox consumer cursor with the worker.
   let deferred=state.deferred_host.as_deref().map_or(0,BTreeMap::len);
   state.core.pending()+deferred.max(unsafe{self.direct_inbox.pending_consumer()})
  },|quota|quota.count())
 }
 /// Admission closes before teardown. A live query never waits for execution.
 pub fn is_closed(&self)->bool{self.closed_atomic.load(Ordering::SeqCst)}
 #[inline] pub(super) fn is_closed_seqcst(&self)->bool{self.closed_atomic.load(Ordering::SeqCst)}
 pub(crate) fn mark_lifecycle(&self){self.has_lifecycle.store(true,Ordering::SeqCst);}
 #[inline] pub(super) fn mark_pg(&self){self.has_pg.store(true,Ordering::SeqCst);}
 #[inline] pub(super) fn has_pg(&self)->bool{self.has_pg.load(Ordering::SeqCst)}
 pub(crate) fn mark_used_io(&self){self.used_io.store(true,Ordering::SeqCst);}
 pub(super) fn suspend_actor(&self)->bool{!self.suspended.swap(true,Ordering::AcqRel)}
 pub(super) fn resume_actor(&self)->bool{
  let was=self.suspended.swap(false,Ordering::AcqRel);
  if was{
   let mut state=lock(&self.state);
   if !state.closed {
    self.schedule(&mut state);
   }
  }
  was
 }
 pub(super) fn is_suspended(&self)->bool{self.suspended.load(Ordering::Acquire)}
 pub(super) fn set_traced(&self,enabled:bool)->bool{self.traced.swap(enabled,Ordering::AcqRel)}
 pub(super) fn is_traced(&self)->bool{self.traced.load(Ordering::Relaxed)}
 pub fn is_ready(&self)->bool{let state=lock(&self.state);state.ready&&!state.closed&&!state.stopping}
 pub(crate) fn gate_startup(&self){lock(&self.state).ready=false;}
 pub(crate) fn finish_startup(&self)->bool{let mut state=lock(&self.state);if state.closed||state.stopping{return false;}state.ready=true;true}
 pub(crate) fn exit_context(&self)->Option<Options>{lock(&self.state).exit_context.as_deref().cloned()}
 pub fn exit_reason(&self)->Option<ExitReason>{if !self.is_closed(){return None;}let state=lock(&self.state);if state.closed{state.exit.as_deref().cloned()}else{None}}
 pub(crate) fn stop_with_reason(&self,reason:ExitReason){self.stop_with_context(reason,None);}
 pub(crate) fn stop_with_context(&self,reason:ExitReason,context:Option<Options>){let mut state=lock(&self.state);if !state.closed{state.exit=Some(Box::new(reason));state.exit_context=context.map(Box::new);self.close_locked(&mut state);}}
 fn stop_after_turn(&self){
  let mut state=lock(&self.state);if state.closed{return;}state.stopping=true;state.exit=Some(Box::new(ExitReason::Normal));state.core.seal();state.deferred_host=None;
  if state.core.pending()==0{self.close_locked(&mut state);}
 }
 /// Reject new incoming messages, let any in-flight turn finish, and close
 /// immediately if idle. Returns `true` if the Actor is still draining.
 pub(crate) fn begin_shutdown(&self,reason:ExitReason)->bool{
  let mut state=lock(&self.state);
  if state.closed{return false;}
  state.stopping=true;
  state.exit=Some(Box::new(reason));
  state.core.seal();
  state.deferred_host=None;
  if state.core.pending()==0{
   self.close_locked(&mut state);
   false
  }else{
   true
  }
 }
 fn cancel_request(&self,budget:&Arc<crate::owned_async::SharedBudget>){
  let mut state=lock(&self.state);
  if state.core.cancel_budget(budget){self.retire_wait(&mut state);}
  if state.stopping&&state.core.pending()==0{self.close_locked(&mut state);}
  else if state.wait.is_none()&&state.core.pending()>0{self.schedule(&mut state);}
 }
 pub fn statistics(&self)->crate::eval::Stats{lock(&self.state).core.statistics()}
 pub fn try_call(&self,handler:u32,arguments:Vec<Value>)->Result<Call,Rejected>{
  let defaults=self.env.defaults.as_ref();
  #[cfg(feature="actor-profile")]
  let profile_req=crate::perf::request::is_enabled();
  #[cfg(not(feature="actor-profile"))]
  let profile_req=false;
  if !profile_req&&defaults.shared.is_none()&&defaults.deadline.is_none()&&defaults.cancel.is_none(){
   if self.mailbox_quota.is_none(){
    let _gate=match self.env.gate.admit(false){Ok(gate)=>gate,Err(fault)=>return Err(Rejected{fault,arguments})};
    return self.admit_ordered_host(handler,arguments,defaults);
   }
   if let Some(quota)=self.mailbox_quota.as_ref(){
    if quota.count()==0&&!self.scheduled_atomic.load(Ordering::Acquire)&&!self.env.process.requested()
     &&!self.env.gate.pauses_shell_type(self.actor_type)&&!self.env.gate.pause_release_mailbox.load(Ordering::Acquire)
    {
     if let Ok(_gate)=self.env.gate.admit(false){
      if let Ok(mut state)=self.state.try_lock(){
       if !state.closed&&!state.stopping&&state.ready&&!state.scheduled
        &&state.wait.is_none()&&state.direct_receive.is_none()&&state.direct_tcp_read.is_none()
        &&unsafe{self.direct_inbox.is_empty_consumer()}
       {
        if let Ok(_res)=quota.reserve_values(&arguments){
         if let Some(invocation)=state.core.try_inline_scalar_wire_reply(handler,&arguments,defaults){
          self.sync_obs_telemetry(&state.core);
          self.env.trace.record(self.id,"admit",Some(handler));
          self.env.trace.record(self.id,"complete",Some(handler));
          return Ok(Call{invocation,cancel:None,actor:Weak::new(),isolated:self.isolated,scope:None,control:false});
         }
         if state.core.is_sync_local_handler(handler){
          match state.core.try_inline_local_sync_wire_reply(handler,&arguments,defaults,4096,None){
           Ok(Some((invocation,failed,yielded)))=>{
            self.sync_obs_telemetry(&state.core);
            self.env.trace.record(self.id,"admit",Some(handler));
            if failed{self.close_failed_turn(&mut state);}
            let (cancel,actor)=if yielded{
             let flag=Arc::new(AtomicBool::new(false));
             state.core.attach_current_cancel(&flag);
             state.core.attach_active_mailbox(Some(_res));
             self.schedule(&mut state);
             (Some(flag),self.this.clone())
            }else{
             self.env.trace.record(self.id,"complete",Some(handler));
             (None,Weak::new())
            };
            return Ok(Call{invocation,cancel,actor,isolated:self.isolated,scope:None,control:false});
           }
           Ok(None)=>{}
           Err(fault)=>return Err(Rejected{fault,arguments}),
          }
         }
        }
       }
      }
     }
    }
   }
  }
  self.try_call_with_options(handler,arguments,defaults.clone())
 }
 /// Per-call cancellation is owned by the returned handle. A raw shared
 /// atomic flag cannot notify a parked Actor, so supplied flags are rejected.
 pub fn try_call_with_options(&self,handler:u32,arguments:Vec<Value>,mut options:Options)->Result<Call,Rejected>{
  self.admit_call(handler,arguments,&mut options,false,0)
 }
 /// Blocking embeddings may execute one bounded first slice on their caller
 /// thread. Only an idle, unscheduled Actor is eligible; awaits and remaining
 /// work retain the ordinary scheduler/wait-registry path. Never call this
 /// from a socket Reactor or another latency-sensitive administrative loop.
 pub fn try_call_inline(&self,handler:u32,arguments:Vec<Value>)->Result<Call,Rejected>{
  self.try_call_inline_with_options(handler,arguments,self.env.defaults.as_ref().clone())
 }
 /// Inline host call using explicitly supplied per-call options.
 pub fn try_call_inline_with_options(&self,handler:u32,arguments:Vec<Value>,mut options:Options)->Result<Call,Rejected>{
  self.admit_call(handler,arguments,&mut options,false,64)
 }
 /// Typed in-process counterpart of the bounded host call.
 #[doc(hidden)]
 pub fn try_call_local_inline_with_options(&self,handler:u32,arguments:Vec<Value>,mut options:Options)->Result<LocalCall,Rejected>{
  let _gate=match self.env.gate.admit(false){Ok(gate)=>gate,Err(fault)=>return Err(Rejected{fault,arguments})};
  self.admit_local_unguarded(handler,arguments,&mut options,64)
 }
 /// Synchronous host fast path for a bounded, pure scalar reply only.
 /// The caller must still isolate and collect its Service request report.
 #[doc(hidden)]
 pub fn try_call_scalar_reply(&self,handler:u32,arguments:&[Value],options:&Options)
  ->Option<(Value,crate::eval::Stats)>{
  let _gate=self.env.gate.try_fast_ticket()?;
  let mut state=self.state.try_lock().ok()?;
  if state.closed||state.stopping||!state.ready||state.scheduled
   ||self.env.process.requested()||state.wait.is_some()||state.direct_receive.is_some()||state.direct_tcp_read.is_some()
   ||self.scheduled_atomic.load(Ordering::Acquire)
   ||!unsafe{self.direct_inbox.is_empty_consumer()}{
   return None;
  }
  // The empty check is the admission boundary. Later sends can set the
  // scheduler token, but cannot execute until this state guard is released.
  let completed=state.core.try_inline_scalar_reply(handler,arguments,options)?;
  self.env.trace.record(self.id,"admit",Some(handler));
  self.env.trace.record(self.id,"complete",Some(handler));
  Some(completed)
 }
 /// Synchronous typed in-process host call backed by a TLS-pooled one-shot
 /// `CompletionSlot` (zero `mpsc::channel`, zero `Mutex<CallReport>`, zero
 /// `WireValue` encode/decode). Executes inline when the target Actor is idle
 /// and parks on the pooled slot via `thread::park_timeout` when busy.
 pub fn call_typed_sync(&self,handler:u32,arguments:Vec<Value>,timeout:Duration)->Result<Option<Value>,Fault>{
  let _gate=self.env.gate.admit(false)?;
  let defaults=self.env.defaults.as_ref();
  // Fast inline path for idle, unscheduled actors (zero slot / zero wakeup).
  if defaults.shared.is_none()&&defaults.deadline.is_none()&&defaults.cancel.is_none(){
   if let Ok(mut state)=self.state.try_lock(){
    if !state.closed&&!state.stopping&&state.ready&&!state.scheduled
     &&state.wait.is_none()&&state.direct_receive.is_none()&&state.direct_tcp_read.is_none()
     &&!self.scheduled_atomic.load(Ordering::Acquire)
     &&!self.env.process.requested()
     &&!self.env.gate.pauses_shell_type(self.actor_type)
     &&!self.env.gate.pause_release_mailbox.load(Ordering::Acquire)
     &&unsafe{self.direct_inbox.is_empty_consumer()}
    {
     if let Some((reply,_))=state.core.try_inline_scalar_reply(handler,&arguments,defaults){
      self.sync_obs_telemetry(&state.core);
      self.env.trace.record(self.id,"admit",Some(handler));
      self.env.trace.record(self.id,"complete",Some(handler));
      return Ok(Some(reply));
     }
     if state.core.is_sync_local_handler(handler){
      if let Ok(crate::async_actor::SyncLocalOutcome::Completed(res))=state.core.try_run_local_sync_with_host(handler,&arguments,defaults,4096,None){
       self.sync_obs_telemetry(&state.core);
       self.env.trace.record(self.id,"admit",Some(handler));
       if res.is_err(){self.close_failed_turn(&mut state);}
       else{self.env.trace.record(self.id,"complete",Some(handler));}
       return res;
      }
     }
    }
   }
  }
  let slot=CompletionSlot::acquire();
  let slot_cb=Arc::clone(&slot);
  let mut options=defaults.clone();
  let cancel=Arc::new(AtomicBool::new(false));
  options.cancel=Some(Arc::clone(&cancel));
  {
   let mut state=self.lock_and_fold_directs();
   if state.closed||state.stopping{return Err(Fault::Cancelled);}
   if !state.ready{return Err(invalid("Actor initialization has not completed"));}
   state.core.try_call_callback(handler,arguments,options,Box::new(move|res|{
    slot_cb.complete(res);
   })).map_err(|r|r.fault)?;
   self.env.trace.record(self.id,"admit",Some(handler));
   self.schedule(&mut state);
  }
  match slot.wait_timeout(timeout){
   Some(res)=>{
    CompletionSlot::release(slot);
    res
   }
   None=>{
    cancel.store(true,Ordering::Release);
    Err(Fault::DeadlineExceeded)
   }
  }
 }
 pub(crate) fn try_startup(&self,handler:u32,arguments:Vec<Value>,mut options:Options)->Result<Call,Rejected>{
  self.admit_call(handler,arguments,&mut options,true,0)
 }
 fn admit_call(&self,handler:u32,arguments:Vec<Value>,options:&mut Options,startup:bool,inline:u32)->Result<Call,Rejected>{
  if startup{return self.admit_unguarded(handler,arguments,options,startup,inline);}
  let _gate=match self.env.gate.admit(false){Ok(gate)=>gate,Err(fault)=>return Err(Rejected{fault,arguments})};
  if inline==0&&self.mailbox_quota.is_none()&&options.shared.is_none()&&options.deadline.is_none()
   &&options.cancel.is_none(){
   return self.admit_ordered_host(handler,arguments,options);
  }
  self.admit_unguarded(handler,arguments,options,startup,inline)
 }
 // Ordinary unscoped host calls to unbounded mailboxes publish their
 // position, not a copy of all older direct sends. All other admission
 // modes keep the established (including finite reservation) path.
 fn admit_ordered_host(&self,handler:u32,arguments:Vec<Value>,options:&Options)->Result<Call,Rejected>{
  let mut state=lock(&self.state);
  if state.closed||state.stopping||!state.ready{
   return Err(Rejected{fault:if state.closed||state.stopping{Fault::Cancelled}else{invalid("Actor initialization has not completed")},arguments});
  }
  let pending=!unsafe{self.direct_inbox.is_empty_consumer()};
  #[cfg(feature="actor-profile")]
  let profile_req=crate::perf::request::is_enabled();
  #[cfg(not(feature="actor-profile"))]
  let profile_req=false;
  if !profile_req&&!pending&&!state.scheduled&&state.wait.is_none()&&state.direct_receive.is_none()&&state.direct_tcp_read.is_none()
   &&!self.env.process.requested()
   &&!self.scheduled_atomic.load(Ordering::Acquire)
   &&!self.env.gate.pauses_shell_type(self.actor_type)
   &&!self.env.gate.pause_release_mailbox.load(Ordering::Acquire){
   if let Some(invocation)=state.core.try_inline_scalar_wire_reply(handler,&arguments,options){
    self.env.trace.record(self.id,"admit",Some(handler));
    self.env.trace.record(self.id,"complete",Some(handler));
    return Ok(Call{invocation,cancel:None,actor:Weak::new(),isolated:self.isolated,scope:None,control:false});
   }
   if state.core.is_sync_local_handler(handler){
    match state.core.try_inline_local_sync_wire_reply(handler,&arguments,options,4096,None){
     Ok(Some((invocation,failed,yielded)))=>{
      self.env.trace.record(self.id,"admit",Some(handler));
      if failed{self.close_failed_turn(&mut state);}
      let (cancel,actor)=if yielded{
       let flag=options.cancel.clone().unwrap_or_else(||Arc::new(AtomicBool::new(false)));
       state.core.attach_current_cancel(&flag);
       self.schedule(&mut state);
       (Some(flag),self.this.clone())
      }else{
       self.env.trace.record(self.id,"complete",Some(handler));
       (None,Weak::new())
      };
      return Ok(Call{invocation,cancel,actor,isolated:self.isolated,scope:None,control:false});
     }
     Ok(None)=>{}
     Err(fault)=>return Err(Rejected{fault,arguments}),
    }
   }else if state.core.is_inline_host_eligible(handler){
    let send_ctx=InlineSendCtx::new(self,state.core.plan_uses_wait_any(),state.core.current_lifetime(),state.last_direct_ref.take(),state.process_dict.take(),state.cached_table.take(),state.cached_direct_tcp.take(),state.op_cache.take());
    let inline_res=state.core.try_inline_local_sync_wire_reply(handler,&arguments,options,4096,Some(&send_ctx));
    if send_ctx.created_resources.get(){state.owns_resources=true;}
    if let Some(last)=send_ctx.take_last_ref(){state.last_direct_ref=Some(last);}
    state.process_dict=send_ctx.take_process_dict();
    state.cached_table=send_ctx.take_cached_table();state.cached_direct_tcp=send_ctx.take_direct_tcp();send_ctx.drain_new_direct_sockets(&mut state);state.op_cache=send_ctx.take_op_cache();
    match inline_res{
     Ok(Some((invocation,failed,yielded)))=>{
      self.env.trace.record(self.id,"admit",Some(handler));
      if failed{self.close_failed_turn(&mut state);}
      let (cancel,actor)=if yielded{
       let flag=options.cancel.clone().unwrap_or_else(||Arc::new(AtomicBool::new(false)));
       state.core.attach_current_cancel(&flag);
       self.schedule(&mut state);
       (Some(flag),self.this.clone())
      }else{
       self.env.trace.record(self.id,"complete",Some(handler));
       (None,Weak::new())
      };
      return Ok(Call{invocation,cancel,actor,isolated:self.isolated,scope:None,control:false});
     }
     Ok(None)=>{}
     Err(fault)=>return Err(Rejected{fault,arguments}),
    }
   }
  }
  let key=if pending{match self.env.fresh_misc_id(){Ok(id)=>Some(id),Err(fault)=>return Err(Rejected{fault,arguments})}}else{None};
  let cancel=Arc::new(AtomicBool::new(false));
  let mut call_options=options.clone();
  call_options.cancel=Some(Arc::clone(&cancel));
  let invocation=if let Some(key)=key{
   let (invocation,queued)=state.core.prepare_reported(handler,arguments,call_options)?;
   // The actor owns its close serialization here and its ingress is
   // unbounded, so push cannot fail while we own this live state guard.
   if let Err((_,_))=self.direct_inbox.push(Ingress::Host(key)){
    return Err(queued.reject(Fault::Cancelled));
   }
   state.deferred_host.get_or_insert_with(||Box::new(BTreeMap::new())).insert(key,queued);
   invocation
  }else{
   state.core.try_call_reported(handler,arguments,call_options)?
  };
  self.env.trace.record(self.id,"admit",Some(handler));
  let run_inline=key.is_none()&&!state.scheduled&&state.wait.is_none()&&state.direct_receive.is_none()&&state.direct_tcp_read.is_none()
   &&state.core.pending()==1
   &&!self.env.process.requested()
   &&!self.env.gate.pauses_shell_type(self.actor_type)
   &&!self.env.gate.pause_release_mailbox.load(Ordering::Acquire)
   &&state.core.is_inline_host_eligible(handler);
  self.schedule_admitted(state,1024,run_inline,1);
  Ok(Call{invocation,cancel:Some(cancel),actor:self.this.clone(),isolated:self.isolated,scope:None,control:false})
 }
 /// Trusted host admission for work descended from an already accepted call.
 /// This remains open while draining and closes at the prepared barrier.
 pub fn try_call_continuation_with_options(&self,handler:u32,arguments:Vec<Value>,mut options:Options)->Result<Call,Rejected>{
  let _gate=match self.env.gate.admit(true){Ok(gate)=>gate,Err(fault)=>return Err(Rejected{fault,arguments})};
  self.admit_unguarded(handler,arguments,&mut options,false,0)
 }
 fn admit_local_unguarded(&self,handler:u32,arguments:Vec<Value>,options:&mut Options,inline:u32)->Result<LocalCall,Rejected>{
  let mut state=self.lock_and_fold_directs();
  if state.closed||state.stopping||options.cancel.is_some(){
   return Err(Rejected{fault:if state.closed||state.stopping{Fault::Cancelled}else{invalid("use the scheduled call cancellation handle")},arguments});
  }
  if !state.ready{return Err(Rejected{fault:invalid("Actor initialization has not completed"),arguments});}
  let run_inline=inline>0&&!state.scheduled&&state.wait.is_none()&&state.core.pending()==0;
  let cancel=Arc::new(AtomicBool::new(false));options.cancel=Some(Arc::clone(&cancel));
  if let Some(budget)=&options.shared{budget.note_actor(self.id);}
  let invocation=state.core.try_call_local(handler,arguments,options.clone())?;
  if inline>0{self.env.trace.record(self.id,"admit",Some(handler));}
  self.schedule_admitted(state,inline,run_inline,512);
  Ok(LocalCall{invocation,cancel,actor:self.this.clone(),scope:None,control:options.shared.as_ref().is_some_and(|budget|budget.is_control())})
 }
 fn admit_unguarded(&self,handler:u32,arguments:Vec<Value>,options:&mut Options,startup:bool,inline:u32)->Result<Call,Rejected>{
  self.admit_unguarded_then(handler,arguments,options,startup,inline,false,||{})
 }
 fn admit_unguarded_then(&self,handler:u32,arguments:Vec<Value>,options:&mut Options,startup:bool,inline:u32,leaf_only:bool,admitted:impl FnOnce())->Result<Call,Rejected>{
  if let Some(budget)=&options.shared{budget.note_actor(self.id);}
  let mut state=self.lock_and_fold_directs();
  if state.closed||state.stopping||options.cancel.is_some(){
   return Err(Rejected{fault:if state.closed||state.stopping{Fault::Cancelled}else{invalid("use the scheduled call cancellation handle")},arguments});
  }
  if !startup&&!state.ready{return Err(Rejected{fault:invalid("Actor initialization has not completed"),arguments});}
  if startup&&(state.ready||state.core.pending()!=0){return Err(Rejected{fault:invalid("startup admission requires a gated idle Actor"),arguments});}
  let run_inline=inline>0&&!state.scheduled&&state.wait.is_none()&&state.core.pending()==0
   &&(!leaf_only||state.core.is_sync_leaf(handler));
  let cancel=Arc::new(AtomicBool::new(false));options.cancel=Some(Arc::clone(&cancel));
  let invocation=state.core.try_call_reported(handler,arguments,options.clone())?;
  self.env.trace.record(self.id,"admit",Some(handler));
  admitted();
  self.schedule_admitted(state,inline,run_inline,if leaf_only{1}else{512});
  Ok(Call{invocation,cancel:Some(cancel),actor:self.this.clone(),isolated:self.isolated,scope:None,control:options.shared.as_ref().is_some_and(|budget|budget.is_control())})
 }
 fn schedule_admitted(&self,mut state:MutexGuard<'_,State>,inline:u32,run_inline:bool,turn_limit:usize){
  if run_inline&&self.scheduled_atomic.compare_exchange(false,true,Ordering::AcqRel,Ordering::Acquire).is_ok(){
   // The atomic token also covers direct inbox producers which do not
   // take state. Reserving it prevents a competing scheduler execution.
   state.scheduled=true;
   match std::panic::catch_unwind(std::panic::AssertUnwindSafe(||{
    self.drive_with_turn_limit(&mut state,inline as usize,turn_limit)
   })){
    Ok((again,notify_local))=>{
     if again{
      // The inline caller owns the existing token; transfer it, rather
      // than trying to acquire the same token a second time.
      if !self.this.upgrade().is_some_and(|actor|self.env.scheduler.enqueue(actor)){
       self.close_locked(&mut state);
      }
     }
     drop(state);
     if notify_local{self.wake_local();}
    }
    Err(payload)=>{
     state.scheduled=false;
     self.scheduled_atomic.store(false,Ordering::SeqCst);
     self.close_locked(&mut state);
     drop(state);
     self.wake_local();
     std::panic::resume_unwind(payload);
    }
   }
  }else if state.wait.is_none(){self.schedule(&mut state);}
 }
 /// Local fire-and-forget send. Never acquires `self.state` execution lock.
 pub(crate) fn try_send_direct(&self,handler:u32,arguments:crate::owned_async::DirectArgs,options:Option<Options>)->Result<(),Fault>{
  if self.closed_atomic.load(Ordering::Acquire){return Err(Fault::Cancelled);}
  self.try_send_direct_open(handler,arguments,options)
 }
 #[inline]
 fn try_send_direct_scalars(&self,handler:u32,scalars:crate::owned_async::InlineScalars)->Result<bool,Fault>{
  if self.closed_atomic.load(Ordering::Acquire){return Err(Fault::Cancelled);}
  self.try_send_direct_scalars_open(handler,scalars)
 }
 #[inline]
 fn try_send_direct_scalars_open(&self,handler:u32,scalars:crate::owned_async::InlineScalars)->Result<bool,Fault>{
  if self.try_push_direct_scalars_open(handler,scalars)?{
   self.schedule_inbox();
   Ok(true)
  }else{Ok(false)}
 }
 #[inline]
 fn try_push_direct_scalars_open(&self,handler:u32,scalars:crate::owned_async::InlineScalars)->Result<bool,Fault>{
  if self.closed_atomic.load(Ordering::Acquire){return Err(Fault::Cancelled);}
  if self.mailbox_quota.is_some(){return Ok(false);}
  let _gate=self.env.gate.admit(true)?;
  let ingress=if let Some(value)=scalars.single_u64(){
   Ingress::SendU64{handler,value}
  }else{
   Ingress::SendScalars{handler,meta:scalars.meta,values:scalars.values}
  };
  self.direct_inbox.push(ingress).map_err(|(err,_)|match err{
   crate::mpsc_inbox::PushError::Closed=>Fault::Cancelled,
   crate::mpsc_inbox::PushError::Full=>invalid("Actor mailbox backpressure limit reached"),
  })?;
  self.env.trace.record(self.id,"send",Some(handler));
  Ok(true)
 }
 fn try_send_direct_flat(&self,handler:u32,payload:Box<crate::cranelift_jit::flat_msg::FlatJitPayload>)->Result<Option<Box<crate::cranelift_jit::flat_msg::FlatJitPayload>>,Fault>{
  if self.closed_atomic.load(Ordering::Acquire){return Err(Fault::Cancelled);}
  self.try_send_direct_flat_open(handler,payload)
 }
 #[inline]
 fn try_push_direct_flat_open(&self,handler:u32,payload:Box<crate::cranelift_jit::flat_msg::FlatJitPayload>)->Result<Option<Box<crate::cranelift_jit::flat_msg::FlatJitPayload>>,Fault>{
  if self.closed_atomic.load(Ordering::Acquire){return Err(Fault::Cancelled);}
  if self.mailbox_quota.is_some(){return Ok(Some(payload));}
  let _gate=self.env.gate.admit(true)?;
  self.direct_inbox.push(Ingress::SendFlat{handler,payload}).map_err(|(err,_)|match err{
   crate::mpsc_inbox::PushError::Closed=>Fault::Cancelled,
   crate::mpsc_inbox::PushError::Full=>invalid("Actor mailbox backpressure limit reached"),
  })?;
  self.env.trace.record(self.id,"send",Some(handler));
  Ok(None)
 }
 #[inline]
 fn try_send_direct_flat_open(&self,handler:u32,payload:Box<crate::cranelift_jit::flat_msg::FlatJitPayload>)->Result<Option<Box<crate::cranelift_jit::flat_msg::FlatJitPayload>>,Fault>{
  if let Some(payload)=self.try_push_direct_flat_open(handler,payload)?{return Ok(Some(payload));}
  self.schedule_inbox();
  Ok(None)
 }
 #[inline]
 fn try_send_direct_open(&self,handler:u32,arguments:crate::owned_async::DirectArgs,options:Option<Options>)->Result<(),Fault>{
  let _gate=self.env.gate.admit(true)?;
  self.send_admitted_unchecked(handler,arguments,options)
 }
 fn send_admitted(&self,handler:u32,arguments:crate::owned_async::DirectArgs,options:Option<Options>)->Result<(),Fault>{
  if self.closed_atomic.load(Ordering::Acquire){return Err(Fault::Cancelled);}
  self.send_admitted_unchecked(handler,arguments,options)
 }
 #[inline]
 fn send_admitted_unchecked(&self,handler:u32,arguments:crate::owned_async::DirectArgs,options:Option<Options>)->Result<(),Fault>{
  self.publish_admitted_unchecked(handler,arguments,options)?;
  self.schedule_inbox();
  Ok(())
 }
 #[inline]
 fn publish_admitted_unchecked(&self,handler:u32,arguments:crate::owned_async::DirectArgs,options:Option<Options>)->Result<(),Fault>{
  if let Some(budget)=options.as_ref().and_then(|o|o.shared.as_ref()){budget.note_actor(self.id);}
  let reservation=self.mailbox_quota.as_ref().map(|q|q.reserve_values(arguments.as_slice())).transpose()?;
  let ingress=match (&arguments,&options,&reservation){
   (crate::owned_async::DirectArgs::One(Value::U64(value)),None,None)=>Ingress::SendU64{handler,value:*value},
   _=>Ingress::Send(DirectMessage::new(handler,arguments,options,reservation)),
  };
  self.direct_inbox.push(ingress).map_err(|(err,_)|match err{
   crate::mpsc_inbox::PushError::Closed=>Fault::Cancelled,
   crate::mpsc_inbox::PushError::Full=>invalid("Actor mailbox backpressure limit reached"),
  })?;
  self.env.trace.record(self.id,"send",Some(handler));
  Ok(())
 }
 // Coalesce cancellation notifications per target. The atomic flag on the
 // specific request is authoritative; no extra unbounded command queue.
 fn signal_direct_cancel(&self){
  // RMWs chain concurrent producers' flag publications even when their
  // notifications coalesce into the same pending bit.
  self.cancel_pending.swap(true,Ordering::AcqRel);
  self.schedule_atomic();
 }
 #[inline]
 fn try_claim_schedule(&self)->Option<Arc<ScheduledActor>>{
  if self.closed_atomic.load(Ordering::Acquire)||self.suspended.load(Ordering::Acquire){return None;}
  if !self.scheduled_atomic.load(Ordering::SeqCst)&&!self.scheduled_atomic.swap(true,Ordering::AcqRel){
   if let Some(actor)=self.this.upgrade(){return Some(actor);}
   self.scheduled_atomic.store(false,Ordering::Release);
  }
  None
 }
 fn schedule_inbox(&self){
  // Inbox publication exchanges its head before this load. If we observe
  // the old true token, the consumer's subsequent ordered clear/recheck
  // observes either that head or its successor, even before linking.
  if !self.scheduled_atomic.load(Ordering::SeqCst){self.schedule_atomic();}
 }
 fn schedule_atomic(&self){
  if self.closed_atomic.load(Ordering::Acquire)||self.suspended.load(Ordering::Acquire){return;}
  // Replies and cancellation do not publish through the inbox head. Their
  // release must synchronize with the clear even when the token was true.
  if !self.scheduled_atomic.swap(true,Ordering::SeqCst)
   && !self.this.upgrade().is_some_and(|actor|self.env.scheduler.enqueue(actor)){
    self.scheduled_atomic.store(false,Ordering::Release);
   }
 }
 fn schedule(&self,state:&mut State){
  if state.closed||state.scheduled||self.suspended.load(Ordering::Acquire){return;}
  state.scheduled=true;
  if self.scheduled_atomic.swap(true,Ordering::AcqRel){return;}
  if !self.this.upgrade().is_some_and(|actor|self.env.scheduler.enqueue(actor)){
   self.scheduled_atomic.store(false,Ordering::Release);
   self.close_locked(state);
  }
 }
 #[inline]
 fn arm_direct_read_ticket(&self,ticket:cel_net::sockets::DirectReadTicket){
  self.direct_read_ready.store(DIRECT_READ_WAIT,Ordering::Relaxed);
  self.direct_read_token.store(encode_direct_read_token(ticket.invocation,ticket.ordinal),Ordering::Release);
 }
 #[inline]
 fn clear_direct_read_ticket(&self){
  self.direct_read_token.store(0,Ordering::Release);
  self.direct_read_ready.store(DIRECT_READ_WAIT,Ordering::Release);
 }
 #[inline]
 pub(crate) fn is_direct_protocol_live(&self,token:u64)->bool{
  !self.closed_atomic.load(Ordering::Acquire)&&self.direct_read_token.load(Ordering::Acquire)==token
 }
 #[inline]
 pub(crate) fn complete_direct_protocol(&self,token:u64,timed_out:bool){
  if self.direct_read_token.load(Ordering::Acquire)!=token{return;}
  let code=if timed_out{DIRECT_READ_TIMED_OUT}else{DIRECT_READ_READABLE};
  let _=self.direct_read_ready.compare_exchange(DIRECT_READ_WAIT,code,Ordering::SeqCst,Ordering::Relaxed);
  if self.direct_read_token.load(Ordering::Acquire)==token&&!self.suspended.load(Ordering::Acquire){
   self.schedule_atomic();
  }
 }
 #[inline]
 fn push_owned_direct_socket_in(state:&mut State,handle:u64){
  let list=state.owned_direct_sockets.get_or_insert_with(||Box::new(Vec::with_capacity(2)));
  if !list.contains(&handle){list.push(handle);}
 }
 #[inline]
 fn remove_owned_direct_socket_in(state:&mut State,handle:u64){
  if let Some(list)=state.owned_direct_sockets.as_mut(){
   if let Some(pos)=list.iter().position(|&h|h==handle){
    list.swap_remove(pos);
    if list.is_empty(){state.owned_direct_sockets=None;}
   }
  }
 }
 pub(crate) fn add_owned_direct_socket(&self,handle:u64){
  let mut state=lock(&self.state);
  Self::push_owned_direct_socket_in(&mut state,handle);
 }
 pub(crate) fn try_add_owned_direct_socket(&self,handle:u64)->bool{
  let Ok(mut state)=self.state.try_lock() else{return false;};
  if state.closed{return false;}
  Self::push_owned_direct_socket_in(&mut state,handle);
  true
 }
 pub(crate) fn remove_owned_direct_socket(&self,handle:u64){
  let mut state=lock(&self.state);
  Self::remove_owned_direct_socket_in(&mut state,handle);
  if state.cached_direct_tcp.as_ref().is_some_and(|(h,_)|*h==handle){state.cached_direct_tcp=None;}
 }
 pub(crate) fn take_owned_direct_sockets(&self)->Vec<u64>{
  let mut state=lock(&self.state);
  state.cached_direct_tcp=None;
  state.owned_direct_sockets.take().map(|b|*b).unwrap_or_default()
 }
 pub(crate) fn close_owned_direct_sockets(&self,io:&crate::std_io::Handle){
  let handles={
   let mut state=lock(&self.state);
   state.cached_direct_tcp=None;
   state.owned_direct_sockets.take()
  };
  if let Some(list)=handles{
   for handle in *list{
    io.close_direct_owned(handle,self.id);
   }
  }
 }
 #[inline]
 fn cached_direct_tcp<'a>(state:&'a mut State,io:&crate::std_io::Handle,handle:u64)->Option<&'a Arc<cel_net::sockets::DirectTcp>>{
  if state.cached_direct_tcp.as_ref().is_some_and(|(h,d)|*h==handle&&!d.is_closed()){
   return state.cached_direct_tcp.as_ref().map(|(_,d)|d);
  }
  let direct=io.lookup_direct_tcp(handle)?;
  state.cached_direct_tcp=Some((handle,direct));
  state.cached_direct_tcp.as_ref().map(|(_,d)|d)
 }
 fn retire_wait(&self,state:&mut State){
  if let Some(slot)=state.wait.take(){self.env.waits.discard(slot.ticket);}
  if let Some(wait)=state.direct_tcp_read.take(){
   self.clear_direct_read_ticket();
   match wait.kind{
    DirectTcpReadKind::Raw{direct,..}=>direct.cancel_direct_reader(),
    DirectTcpReadKind::Mode(mode_wait)=>{
     if !mode_wait.bytes.is_empty(){mode_wait.direct.poison_and_close_write();}
     else{mode_wait.direct.cancel_direct_reader();}
    }
    DirectTcpReadKind::Write(write_wait)=>{
     if write_wait.offset>0{write_wait.direct.poison_and_close_write();}
     else{write_wait.direct.cancel_direct_writer();}
    }
    DirectTcpReadKind::Connect(direct)=>{
     if let Some(io)=self.env.io.as_ref(){io.abort_direct_connect(wait.handle,&direct);}
     else{direct.close_now();}
    }
    DirectTcpReadKind::Accept(accept_wait)=>{
     accept_wait.listener.cancel_direct_acceptor();
    }
    DirectTcpReadKind::Protocol(proto_slot)=>{
     proto_slot.cancel();
    }
    DirectTcpReadKind::UdpRecv(udp_wait)=>{
     udp_wait.udp.cancel_direct_reader();
    }
    #[cfg(target_os="linux")]
    DirectTcpReadKind::WsRecv(ws_wait)=>{
     ws_wait.session.cancel_direct_reader();
    }
   }
  }
  if let Some(wait)=state.direct_receive.take(){
   if let Some(timer)=wait.timer{self.env.waits.discard(timer);}
   if let Some(refs)=self.direct_refs.get(){
    if let Some(entry)=lock(refs).entries.get_mut(&wait.reference){entry.waiting=false;}
   }
  }
  state.effect=None;
  state.partial_write=None;
 }
 fn close_locked(&self,state:&mut State){
  self.close_locked_inner(state,true);
 }
 fn close_locked_inner(&self,state:&mut State,queue_exit:bool){
  if state.closed{return;}
  self.env.trace.record(self.id,"exit",None);
  if state.exit.is_none(){state.exit=Some(Box::new(ExitReason::Shutdown));}
  if state.exit_context.is_none(){state.exit_context=state.core.current_options().or_else(||state.core.last_options()).map(Box::new);}
  // An idle Actor's previous successful turn no longer owns that request.
  // In particular, collecting a Shared cell after Get must not cancel the
  // caller that is still receiving its already committed reply.
  if let Some(budget)=state.core.current_options().and_then(|options|options.shared).filter(|budget|budget.is_request()){budget.fail(Fault::Cancelled);}
  self.closed_atomic.store(true,Ordering::SeqCst);
  self.direct_inbox.close();
  state.deferred_host=None;
  state.process_dict=None;
  state.cached_table=None;
 state.cached_direct_tcp=None;
  state.op_cache=None;
  if let Some(mut staged)=state.staged_batch.take(){
   let has_fast=self.env.gate.try_fast_ticket();
   for bucket in &mut staged.buckets{
    if let Some(target)=bucket.target.take(){
     let _=InlineSendCtx::flush_bucket_items(&target,&mut bucket.items,has_fast.is_some());
    }
   }
  }
  state.flat_pending.drain();
  self.flat_recycle.drain();
  // Retire published messages immediately, including their reservations.
  // A producer already inside push may still publish during close; the
  // inbox destructor retires that remaining prefix when its last owner drops.
  while let Some(message)=unsafe{self.direct_inbox.pop_ready()}{drop(message);}
  unsafe{self.direct_inbox.release_retired_consumer();}
  state.last_direct_ref=None;self.last_direct_ref_bytes.store(0,Ordering::Release);
  if let Some(refs)=self.direct_refs.get(){
   let drained=lock(refs).drain_all();
   for entry in drained{entry.cancel();}
  }
  state.core.flush_hot_state();
  state.closed=true;state.scheduled=false;self.scheduled_atomic.store(false,Ordering::Release);self.retire_wait(state);state.core.shutdown();
  if std::mem::take(&mut state.owns_resources){self.env.concurrent.retire(self.id);}
  // Publish once, after the exit reason and resources are finalized.
  // Drop of an unpublished/rejected Actor has no owner map entry and
  // must not queue an event. A registered Actor has a strong owner Arc.
  if queue_exit&&self.this.strong_count()!=0{lock(&self.env.exits).push(self.id);}
 }
 fn try_stop_direct(&self,owner:&Owner,reason:ExitReason,context:Option<Options>)->DirectStopOutcome{
  let mut target_state=match self.state.try_lock(){
   Ok(guard)=>guard,
   Err(std::sync::TryLockError::Poisoned(error))=>error.into_inner(),
   Err(std::sync::TryLockError::WouldBlock)=>return DirectStopOutcome::BusyFallback,
  };
  if target_state.closed{return DirectStopOutcome::AlreadyClosed;}
  target_state.exit=Some(Box::new(reason));
  target_state.exit_context=context.map(Box::new);
  // Store-Load SeqCst Dekker barrier with monitor/link/register/pg/io:
  // publish closed_atomic=true before reading has_lifecycle/has_pg/used_io.
  self.closed_atomic.store(true,Ordering::SeqCst);
  let used_pg=self.has_pg.load(Ordering::SeqCst);
  let can_reap_direct=!self.has_lifecycle.load(Ordering::SeqCst)
   &&!self.used_io.load(Ordering::SeqCst);
  self.close_locked_inner(&mut target_state,!can_reap_direct);
  drop(target_state);
  if can_reap_direct{
   // Retire pg memberships AFTER releasing target_state (never hold actor.state
   // while locking pg shards) and BEFORE removing from directory.
   if used_pg{owner.pg.retire(self.id);}
   let actors_guard=owner.read_actors();
   if !actors_guard.closed{
    let retired=owner.directory.remove_returning(self.id);
    if retired.is_some(){owner.direct_exits.fetch_add(1,Ordering::Relaxed);}
    drop(actors_guard);
    drop(retired);
   }
   DirectStopOutcome::StoppedDirect
  }else{
   DirectStopOutcome::StoppedQueued
  }
 }
 fn direct_refs_box(&self)->Arc<Mutex<DirectRefBox>>{
  Arc::clone(self.direct_refs.get_or_init(||Arc::new(Mutex::new(DirectRefBox::default()))))
 }
 fn try_admit_or_run_local_call(
  &self,
  handler:u32,
  mut arguments:LocalRequestPayload<'_>,
  options:&Options,
  make_callback:impl FnOnce()->(Options,Box<dyn FnOnce(Result<Option<Value>,Fault>)+Send>),
 )->Result<LocalRequestResult,Fault>{
  let _gate=self.env.gate.admit(true)?;
  let mut state=match self.state.try_lock(){
   Ok(guard)=>guard,
   Err(std::sync::TryLockError::Poisoned(error))=>error.into_inner(),
   Err(std::sync::TryLockError::WouldBlock)=>return Ok(LocalRequestResult::BusyFallback),
  };
  if state.closed||state.stopping||!state.ready{return Ok(LocalRequestResult::BusyFallback);}
  if !state.core.is_sync_local_handler(handler){return Ok(LocalRequestResult::BusyFallback);}
  if !self.fold_directs_if_ready(&mut state){return Ok(LocalRequestResult::BusyFallback);}
  if state.wait.is_none()&&state.direct_receive.is_none()&&state.direct_tcp_read.is_none(){
   match state.core.try_run_local_sync(handler,arguments.values(),options,256)?{
    crate::async_actor::SyncLocalOutcome::Completed(res)=>{
     self.sync_obs_telemetry(&state.core);
     if res.is_err(){self.close_failed_turn(&mut state);}
     return Ok(LocalRequestResult::Completed(res));
    }
    crate::async_actor::SyncLocalOutcome::Yielded{handler_id,mut frame,revision,reservation}=>{
     let (call_opts,on_done)=make_callback();
     frame.adopt_options(&call_opts);
     state.core.install_yielded_callback(handler_id,frame,revision,reservation,on_done);
     state.core.flush_hot_state();
     self.schedule(&mut state);
     return Ok(LocalRequestResult::Queued);
    }
    crate::async_actor::SyncLocalOutcome::Fallback=>{}
   }
  }
  let (call_opts,on_done)=make_callback();
  let args=arguments.take();
  match state.core.try_call_callback(handler,args,call_opts,on_done){
   Ok(())=>{
    if state.wait.is_none()&&state.direct_receive.is_none()&&state.direct_tcp_read.is_none(){self.schedule(&mut state);}
    Ok(LocalRequestResult::Queued)
   }
   Err(rejected)=>{arguments.restore(rejected.arguments);Err(rejected.fault)}
  }
 }
 fn try_admit_or_run_local_request(
  &self,
  handler:u32,
  mut arguments:LocalRequestPayload<'_>,
  options:&Options,
  make_callback:impl FnOnce()->(Options,Box<dyn FnOnce(Result<Option<Value>,Fault>)+Send>),
 )->Result<LocalRequestResult,Fault>{
  let _gate=self.env.gate.admit(true)?;
  // Never block acquiring another Actor's execution lock while the caller holds
  // its own execution lock (prevents ABBA deadlock when two Actors mutually
  // send `request` concurrently). On contention, return `BusyFallback` with
  // `arguments` untouched so the caller falls back to the local_actor Driver.
  let mut state=match self.state.try_lock(){
   Ok(guard)=>guard,
   Err(std::sync::TryLockError::Poisoned(error))=>error.into_inner(),
   Err(std::sync::TryLockError::WouldBlock)=>return Ok(LocalRequestResult::BusyFallback),
  };
  if state.closed||state.stopping||!state.ready{return Err(Fault::Cancelled);}
  if !self.fold_directs_if_ready(&mut state){return Ok(LocalRequestResult::BusyFallback);}
  if state.wait.is_none()&&state.direct_receive.is_none()&&state.direct_tcp_read.is_none(){
   match state.core.try_run_local_sync(handler,arguments.values(),options,256)?{
    crate::async_actor::SyncLocalOutcome::Completed(res)=>{
     self.sync_obs_telemetry(&state.core);
     if res.is_err(){self.close_failed_turn(&mut state);}
     return Ok(LocalRequestResult::Completed(res));
    }
    crate::async_actor::SyncLocalOutcome::Yielded{handler_id,mut frame,revision,reservation}=>{
     let (call_opts,on_done)=make_callback();
     // The continuation owns the request's cancellation token, not the
     // caller's token. Commit prior hot turns and refresh its original
     // snapshot before a queued continuation can complete.
     frame.adopt_options(&call_opts);
     state.core.install_yielded_callback(handler_id,frame,revision,reservation,on_done);
     state.core.flush_hot_state();
     self.schedule(&mut state);
     return Ok(LocalRequestResult::Queued);
    }
    crate::async_actor::SyncLocalOutcome::Fallback=>{}
   }
  }
  let (call_opts,on_done)=make_callback();
  let args=arguments.take();
  match state.core.try_call_callback(handler,args,call_opts,on_done){
   Ok(())=>{
    if state.wait.is_none()&&state.direct_receive.is_none()&&state.direct_tcp_read.is_none(){self.schedule(&mut state);}
    Ok(LocalRequestResult::Queued)
   }
   Err(rejected)=>{
    arguments.restore(rejected.arguments);
    Err(rejected.fault)
   }
  }
 }
 fn close_failed_turn(&self,state:&mut State)->bool{
  let Some(fault)=state.core.take_failure() else{return false;};
  if (self.fail_stop||state.stopping)&&lifecycle::is_execution_failure(&fault){
   // finish() has removed the active frame; a failed turn still has to
   // cancel descendants in its request group before this Actor retires.
   if let Some(budget)=state.core.last_options().and_then(|options|options.shared).filter(|budget|budget.is_request()){budget.fail(Fault::Cancelled);}
   state.exit=Some(Box::new(ExitReason::failed(format!("{fault:?}"))));self.close_locked(state);true
  }else{false}
 }
 pub fn shutdown(&self){self.close_locked(&mut lock(&self.state));}
 /// Reclaim per-Actor recycle caches (FlatRecycle, MpscInbox::Recycle, spare_buffers,
 /// cached_burst, cached_table) when the Actor is truly idle without blocking busy workers.
 pub(crate) fn reclaim_idle_caches(&self){
  let Ok(mut state)=self.state.try_lock() else{return;};
  if state.closed||state.scheduled||state.core.pending()>0||state.wait.is_some()||state.direct_receive.is_some()||state.direct_tcp_read.is_some(){return;}
  if !unsafe{self.direct_inbox.is_empty_consumer()}{return;}
  state.cached_table=None;
 state.cached_direct_tcp=None;
  state.flat_pending.drain();
  self.flat_recycle.drain();
  unsafe{self.direct_inbox.release_retired_consumer();}
  state.core.release_idle_caches();
 }
 pub fn replace_shell_entry(&self,plan:Arc<Plan>,image:Arc<CodeImage>)->Result<(),Fault>{
  let _gate=self.env.gate.admit(false)?;
  let mut state=self.lock_and_fold_directs();
  if state.closed||state.stopping||!state.ready||state.wait.is_some(){return Err(Fault::Cancelled);}
  state.core.replace_shell_entry(plan,image)
 }
 fn cancel(&self,flag:&Arc<AtomicBool>){
  let mut state=lock(&self.state);
  if let Some(calls)=state.deferred_host.as_mut(){
   // Dropping the prepared reply owner sends Cancelled now; the mailbox
   // marker remains a harmless FIFO position until the receiver reaches it.
   if let Some(key)=calls.iter().find_map(|(id,queued)|queued.has_cancel_flag(flag).then_some(*id)){
    calls.remove(&key);
   }
  }
  if state.core.cancel_flag(flag){self.retire_wait(&mut state);}
  if state.stopping&&state.core.pending()==0{self.close_locked(&mut state);}
  else if state.wait.is_none()&&state.core.pending()>0{self.schedule(&mut state);}
 }
 pub fn upgrade_when_idle(&self,plan:Arc<Plan>,image:Arc<CodeImage>)->Result<u64,Fault>{
  let _gate=self.env.gate.admit(false)?;
  let mut state=lock(&self.state);
  if state.closed{return Err(Fault::Cancelled);}
  state.core.upgrade_when_idle(plan,image)
 }
 /// Stage one authenticated additive release without cancelling an old wait.
 pub fn request_upgrade(&self,plan:Arc<Plan>,image:Arc<CodeImage>)->Result<Upgrade,Fault>{
  let _gate=self.env.gate.admit(false)?;
  let mut state=lock(&self.state);
  if state.closed||state.stopping||!state.ready{return Err(Fault::Cancelled);}
  state.core.request_upgrade(plan,image)
 }
 pub fn cancel_upgrade(&self,receipt:&Upgrade)->bool{lock(&self.state).core.cancel_upgrade(receipt)}
 fn register(&self,state:&mut State,mut request:AwaitRequest,pending_inline_call:Option<(cel_mailbox::Reference,u128,u32)>)->Result<(),Fault>{
  if let Some((reference,target_type,handler))=pending_inline_call{
   let now=Instant::now();
   let timeout=now.checked_add(self.env.timeout).ok_or_else(||invalid("call timeout overflow"))?;
   let at=state.core.current_deadline().map_or(timeout,|d|d.min(timeout));
   let id=match self.env.fresh_misc_id(){
    Ok(id)=>id,
    Err(fault)=>{
     if let Some(refs)=self.direct_refs.get(){if let Some(entry)=lock(refs).remove_entry(&reference){entry.cancel();}}
     return Err(fault);
    }
   };
   let runnable:Arc<dyn Runnable>=Arc::new(WakeActor{actor:self.this.clone(),ticket:request.ticket,run_ready:false});
   let image=state.core.code_image();
   let timer=match self.env.waits.register_timer_for(self as *const Self as u64,id,image,runnable,at,state.core.current_deadline()){
    Ok(timer)=>Some(timer),
    Err(e)=>{
     if let Some(refs)=self.direct_refs.get(){if let Some(entry)=lock(refs).remove_entry(&reference){entry.cancel();}}
     return Err(invalid(format!("direct call timer: {e:?}")));
    }
   };
   state.direct_receive=Some(Box::new(DirectReceiveWait{reference,actor_type:target_type,handler,unwrap:true,deadline:at,await_ticket:request.ticket,timer}));
   let _=self.consume(state);
   return Ok(());
  }
  // take_request checked cancellation/deadline under this Actor's execution lock.
  // Immediate host replies can resume the frame directly without a mailbox round trip.
  let mutex_wait=if let Some((module,op,output))=celc_async_mir::builtins::concurrent_operation(&request.callee){
   if !crate::concurrent::accepts(output,request.result_shape.as_deref()){return Err(invalid("shared resource effect reply signature mismatch"));}
   let scope=state.core.current_lifetime().ok_or(Fault::Cancelled)?;
   let action=if module=="pg" {
    self.owner.upgrade().ok_or_else(||"VM stopped".to_owned()).and_then(|owner|{
     owner.pg.run(&owner,self.id,op,&request.arguments)
    }).map(crate::concurrent::Action::Reply)
   }else if module=="sys" {
    self.inspect_actor(state,op,&request.arguments).map(crate::concurrent::Action::Reply)
   }else if module=="process_dict"{
    crate::process_dict::execute(&mut state.process_dict,op,&mut request.arguments).map(crate::concurrent::Action::Reply)
   }else{
    let expected_shape = request.result_shape.as_deref().or_else(|| matches!(output, "Option<Term>" | "Vec<Term>" | "Option<{u64, Term}>" | "{Vec<Term>, Option<u64>}").then(crate::concurrent::ets_bridge::default_term_shape));
    self.env.concurrent.execute_with_shape(self.id,&scope,module,op,&mut request.arguments,&mut state.owns_resources,expected_shape)
   };
   let value=match action{
    Ok(crate::concurrent::Action::Reply(value))=>Some(Value::Ok(Box::new(value))),
    Err(error)=>Some(Value::Err(Box::new(Value::Text(error)))),
    Ok(crate::concurrent::Action::Wait)=>None,
   };
   if value.is_some(){return state.core.resume(request.ticket,value).map_err(|e|crate::async_actor::fault(&e));}
   true
  }else{false};
  let standard_io=celc_async_mir::builtins::is_io(&request.callee);
  let local_actor=celc_async_mir::builtins::is_local_actor(&request.callee);
  if standard_io&&self.env.io.is_none(){return Err(invalid("standard I/O is disabled; attach_with_io is required"));}
  if local_actor&&self.env.local.get().is_none(){return Err(invalid("local Actor driver is not attached"));}
  // Lock-free direct synchronous fast path for fire-and-forget local `send`.
  // Never suspends the caller, never allocates a reply channel, never enters
  // the single-threaded local_actor driver, and never touches target.state.
  if local_actor{
   let local_handle=self.env.local.get().unwrap();
   if let Some((target_type,handler))=local_handle.resolve_direct_send(&request.callee){
    let owner=self.owner.upgrade().ok_or(Fault::Cancelled)?;
    let mut args=std::mem::take(&mut request.arguments).into_iter();
    let Some(Value::Record(receiver))=args.next() else{return Err(invalid("send needs ActorRef"));};
    let [Value::U64(domain),Value::U64(slot)]=receiver.as_slice() else{return Err(invalid("invalid send ActorRef"));};
    if *domain!=owner.domain(){return Err(invalid("ActorRef belongs to a different VM"));}
    let Some(target)=owner.directory.get(*slot).filter(|actor|actor.actor_type==target_type) else{
     return Err(invalid("stale ActorRef or Actor type mismatch"));
    };
    let options=state.core.current_options().and_then(|mut opts|{
     opts.cancel=None;
     if opts.same_detached_limits(&owner.config.frame)&&owner.config.service.is_none(){None}else{Some(opts)}
    });
    let direct_args=match args.next(){
     None=>crate::owned_async::DirectArgs::Empty,
     Some(first)=>match args.next(){
      None=>crate::owned_async::DirectArgs::One(first),
      Some(second)=>{
       let mut payload=Vec::with_capacity(2+args.len());
       payload.push(first);payload.push(second);payload.extend(args);
       crate::owned_async::DirectArgs::Many(payload)
      }
     },
    };
    target.try_send_direct(handler,direct_args,options)?;
    return state.core.resume(request.ticket,None).map_err(|e|crate::async_actor::fault(&e));
   }
   // In-worker zero-Driver-hop fast path for local `spawn` / `stop` / `self_ref`.
   if !local_handle.is_closed(){
    if let Some((epoch,mailbox,plan,image,result_shape))=local_handle.resolve_direct_spawn(&request.callee){
     if request.arguments.is_empty()&&result_shape.as_ref()==request.result_shape.as_deref(){
      let owner=self.owner.upgrade().ok_or(Fault::Cancelled)?;
      let actor=owner.build_actor(plan,image,mailbox,true,false).map_err(|error|invalid(format!("Actor spawn admission: {error:?}")))?;
      let actors_guard=owner.read_actors();
      if actors_guard.closed||owner.scheduler.is_stopped(){
       return Err(invalid(format!("Actor spawn admission: {:?}",Error::Closed)));
      }
      if local_handle.catalog_epoch()==epoch{
       if !owner.publish_actor_bounded(&actor){
        return Err(invalid(format!("Actor spawn admission: {:?}",Error::Full)));
       }
       let id=actor.id();
       drop(actors_guard);
       return state.core.resume(request.ticket,Some(Value::Record(vec![Value::U64(owner.domain()),Value::U64(id)]))).map_err(|e|crate::async_actor::fault(&e));
      }
     }
    }
    if let Some(target_type)=local_handle.resolve_direct_stop(&request.callee){
     if request.arguments.len()==1&&request.result_shape.is_none(){
      if let Some(Value::Record(reference))=request.arguments.first(){
       if let [Value::U64(domain),Value::U64(slot)]=reference.as_slice(){
        let owner=self.owner.upgrade().ok_or(Fault::Cancelled)?;
        if *domain!=owner.domain(){return Err(invalid("ActorRef belongs to a different runtime"));}
        if owner.closed_atomic.load(Ordering::Acquire){return Err(Fault::Cancelled);}
        if *slot==self.id{
         if self.actor_type!=target_type||state.closed{return Err(invalid("stale ActorRef or Actor type mismatch"));}
         state.stopping=true;state.exit=Some(Box::new(ExitReason::Normal));state.core.seal();state.deferred_host=None;
         return state.core.resume(request.ticket,None).map_err(|e|crate::async_actor::fault(&e));
        }
        let Some(target)=owner.directory.get(*slot).filter(|actor|actor.actor_type==target_type&&!actor.is_closed()) else{
         return Err(if owner.closed_atomic.load(Ordering::Acquire){Fault::Cancelled}else{invalid("stale ActorRef or Actor type mismatch")});
        };
        let context=state.core.current_options().unwrap_or_else(||self.env.defaults.as_ref().clone());
        match target.try_stop_direct(&owner,ExitReason::Stopped,Some(context)){
         DirectStopOutcome::StoppedDirect=>{
          return state.core.resume(request.ticket,None).map_err(|e|crate::async_actor::fault(&e));
         }
         DirectStopOutcome::StoppedQueued=>{
          local_handle.wake_if_inflight();
          return state.core.resume(request.ticket,None).map_err(|e|crate::async_actor::fault(&e));
         }
         DirectStopOutcome::AlreadyClosed=>{
          return Err(if owner.closed_atomic.load(Ordering::Acquire){Fault::Cancelled}else{invalid("stale ActorRef or Actor type mismatch")});
         }
         DirectStopOutcome::BusyFallback=>{}
        }
       }
      }
     }
    }
    if let Some(target_type)=local_handle.resolve_direct_self_ref(&request.callee){
     if request.arguments.is_empty(){
      let owner=self.owner.upgrade().ok_or(Fault::Cancelled)?;
      if owner.closed_atomic.load(Ordering::Acquire){return Err(Fault::Cancelled);}
      if self.actor_type!=target_type||state.closed{return Err(invalid("stale ActorRef or Actor type mismatch"));}
      return state.core.resume(request.ticket,Some(Value::Record(vec![Value::U64(owner.domain()),Value::U64(self.id)]))).map_err(|e|crate::async_actor::fault(&e));
     }
    }
    if let Some(target_type)=local_handle.resolve_direct_controlling_process(&request.callee){
     if let [Value::Record(reference),Value::U64(socket)]=request.arguments.as_slice(){
      if let [Value::U64(domain),Value::U64(slot)]=reference.as_slice(){
       let owner=self.owner.upgrade().ok_or(Fault::Cancelled)?;
       if *domain!=owner.domain(){return Err(invalid("ActorRef belongs to a different runtime"));}
       if owner.closed_atomic.load(Ordering::Acquire){return Err(Fault::Cancelled);}
       let target=match owner.remote_link_actor(*slot){
        Ok(target) if target.actor_type==target_type=>target,
        _=>return state.core.resume(request.ticket,Some(Value::Err(Box::new(Value::Text("socket target Actor is closed or has a different type".into()))))).map_err(|e|crate::async_actor::fault(&e)),
       };
       if let Some(io)=owner.io_handle(){
        target.mark_used_io();
        let options=state.core.current_options().unwrap_or_else(||self.env.defaults.as_ref().clone());
        if let Some(res)=io.try_direct_transfer_inline(*socket,self.id,&target,Some(options)){
         if res.is_ok()&&target.id()!=self.id{
          Self::remove_owned_direct_socket_in(state,*socket);
          if state.cached_direct_tcp.as_ref().is_some_and(|(h,_)|*h==*socket){
           state.cached_direct_tcp=None;
          }
         }
         let val=match res{
          Ok(())=>Value::Ok(crate::box_value(Value::Bool(true))),
          Err(msg)=>Value::Err(Box::new(Value::Text(msg))),
         };
         return state.core.resume(request.ticket,Some(val)).map_err(|e|crate::async_actor::fault(&e));
        }
       }
      }
     }
    }
   }
   // In-worker zero-Driver-hop fast path for local `request` / `receive` / `cancel_request`.
   if let Some(owner)=self.owner.upgrade().filter(|owner|owner.config.service.is_none()){
    let cur_opts=state.core.current_options().unwrap_or_else(||self.env.defaults.as_ref().clone());
    let scoped=cur_opts.shared.as_ref().is_some_and(|b|b.is_scoped_work());
    if !scoped&&!state.core.plan_uses_wait_any(){
     if let Some((target_type,handler))=local_handle.resolve_direct_call(&request.callee){
      let Some(Value::Record(receiver))=request.arguments.first() else{return Err(invalid("call needs ActorRef"));};
      let [Value::U64(domain),Value::U64(slot)]=receiver.as_slice() else{return Err(invalid("invalid call ActorRef"));};
      if *domain!=owner.domain(){return Err(invalid("ActorRef belongs to a different VM"));}
      if *slot!=self.id{
       if let Some(target)=owner.directory.get(*slot).filter(|actor|actor.actor_type==target_type){
        let reference=cel_mailbox::Reference::fresh().map_err(|e|invalid(format!("call Ref: {e:?}")))?;
        let mut inserted_ref=false;
        let mut call_exec_opts=cur_opts.clone();
        call_exec_opts.cancel=None;
        let outcome=target.try_admit_or_run_local_call(handler,LocalRequestPayload::Effect(&mut request.arguments),&call_exec_opts,||{
         let refs=self.direct_refs_box();
         let cancel=Arc::new(AtomicBool::new(false));
         lock(&refs).entries.insert(reference,DirectRefEntry{actor_type:target_type,handler,result:None,reply_bytes:0,waiting:true,cancel:Arc::clone(&cancel),target:Arc::downgrade(&target)});
         inserted_ref=true;
         let mut queued_opts=call_exec_opts.clone();
         queued_opts.cancel=Some(cancel);
         let caller_weak=self.this.clone();
         let refs_cb=Arc::clone(&refs);
         let cb:Box<dyn FnOnce(Result<Option<Value>,Fault>)+Send>=Box::new(move |res|{
          let inline_bytes=caller_weak.upgrade().map_or(0,|c|c.last_direct_ref_bytes.load(Ordering::Acquire));
          let wake=lock(&refs_cb).store_reply(&reference,res,Instant::now(),inline_bytes);
          if wake{
           if let Some(caller)=caller_weak.upgrade(){caller.schedule_atomic();}
          }
         });
         (queued_opts,cb)
        });
        match outcome{
         Ok(LocalRequestResult::Completed(res))=>{
          return match res{
           Ok(val)=>state.core.resume(request.ticket,val).map_err(|e|crate::async_actor::fault(&e)),
           Err(fault)=>Err(fault),
          };
         }
         Ok(LocalRequestResult::Queued)=>{
          let setup=(||->Result<(Instant,Option<WaitTicket>),Fault>{
           let now=Instant::now();
           let timeout=now.checked_add(self.env.timeout).ok_or_else(||invalid("call timeout overflow"))?;
           let at=state.core.current_deadline().map_or(timeout,|d|d.min(timeout));
           let id=self.env.fresh_misc_id()?;
           let runnable:Arc<dyn Runnable>=Arc::new(WakeActor{actor:self.this.clone(),ticket:request.ticket,run_ready:false});
           let image=state.core.code_image();
           let timer=Some(self.env.waits.register_timer_for(self as *const Self as u64,id,image,runnable,at,state.core.current_deadline()).map_err(|e|invalid(format!("direct call timer: {e:?}")))?);
           Ok((at,timer))
          })();
          match setup{
           Ok((at,timer))=>{
            state.direct_receive=Some(Box::new(DirectReceiveWait{reference,actor_type:target_type,handler,unwrap:true,deadline:at,await_ticket:request.ticket,timer}));
            return Ok(());
           }
           Err(fault)=>{
            if let Some(refs)=self.direct_refs.get(){
             let entry=lock(refs).remove_entry(&reference);
             if let Some(entry)=entry{entry.cancel();}
            }
            return Err(fault);
           }
          }
         }
         Ok(LocalRequestResult::BusyFallback)=>{
          if inserted_ref{if let Some(refs)=self.direct_refs.get(){lock(refs).remove_entry(&reference);}}
         }
         Err(fault)=>{
          if inserted_ref{if let Some(refs)=self.direct_refs.get(){lock(refs).remove_entry(&reference);}}
          return Err(fault);
         }
        }
       }
      }
     }
     if let Some((target_type,handler))=local_handle.resolve_direct_request(&request.callee){
      let Some(Value::Record(receiver))=request.arguments.first() else{return Err(invalid("request needs ActorRef"));};
      let [Value::U64(domain),Value::U64(slot)]=receiver.as_slice() else{return Err(invalid("invalid request ActorRef"));};
      if *domain!=owner.domain(){return Err(invalid("ActorRef belongs to a different VM"));}
      if *slot!=self.id{
       let Some(target)=owner.directory.get(*slot).filter(|actor|actor.actor_type==target_type) else{
        return Err(invalid("stale ActorRef or Actor type mismatch"));
       };
       let reference=cel_mailbox::Reference::fresh().map_err(|e|invalid(format!("request Ref: {e:?}")))?;
       let mut inserted_ref=false;
       let refs_check=self.direct_refs.get().map(|r|lock(r).check_entry_budget()).transpose();
       refs_check?;
       let outcome=target.try_admit_or_run_local_request(handler,LocalRequestPayload::Effect(&mut request.arguments),&cur_opts,||{
        let refs=self.direct_refs_box();
        let cancel=Arc::new(AtomicBool::new(false));
        lock(&refs).entries.insert(reference,DirectRefEntry{actor_type:target_type,handler,result:None,reply_bytes:0,waiting:false,cancel:Arc::clone(&cancel),target:Arc::downgrade(&target)});
        inserted_ref=true;
        let mut call_opts=cur_opts.clone();
        call_opts.cancel=Some(cancel);
        let caller_weak=self.this.clone();
        let refs_cb=Arc::clone(&refs);
        let cb:Box<dyn FnOnce(Result<Option<Value>,Fault>)+Send>=Box::new(move |res|{
         let inline_bytes=caller_weak.upgrade().map_or(0,|c|c.last_direct_ref_bytes.load(Ordering::Acquire));
         let wake=lock(&refs_cb).store_reply(&reference,res,Instant::now(),inline_bytes);
         if wake{
          if let Some(caller)=caller_weak.upgrade(){caller.schedule_atomic();}
         }
        });
        (call_opts,cb)
       });
       match outcome{
        Ok(LocalRequestResult::Completed(res))=>{
         // Eager in-worker completion: store in inline 1-slot cache (spilling
         // any previous unconsumed slot to `direct_refs`) so the immediately
         // following `receive` hits with zero Mutex/HashMap/Timer overhead.
         if let Some(old)=state.last_direct_ref.take(){
          let refs=self.direct_refs_box();
          let mut guard=lock(&refs);
          guard.insert_completed(*old);
         }
         let reply_bytes=direct_reply_bytes(&res);
         self.last_direct_ref_bytes.store(reply_bytes,Ordering::Release);
         state.last_direct_ref=Some(Box::new(CompletedDirectRef{
          reference,actor_type:target_type,handler,result:res,reply_bytes,arrived:Some(Instant::now()),
         }));
         let ref_val=Value::Record(reference.parts().into_iter().map(Value::U64).collect());
         return state.core.resume(request.ticket,Some(ref_val)).map_err(|e|crate::async_actor::fault(&e));
        }
        Ok(LocalRequestResult::Queued)=>{
         let ref_val=Value::Record(reference.parts().into_iter().map(Value::U64).collect());
         return state.core.resume(request.ticket,Some(ref_val)).map_err(|e|crate::async_actor::fault(&e));
        }
        Ok(LocalRequestResult::BusyFallback)=>{
         if inserted_ref{if let Some(refs)=self.direct_refs.get(){lock(refs).remove_entry(&reference);}}
        }
        Err(fault)=>{
         if inserted_ref{if let Some(refs)=self.direct_refs.get(){lock(refs).remove_entry(&reference);}}
         return Err(fault);
        }
       }
      }
     }
     if let Some((target_type,handler,unwrap))=local_handle.resolve_direct_receive(&request.callee){
      if request.arguments.len()<2{return Err(invalid("receive requires (ref, timeout)"));}
      let selected=parse_ref_value(&request.arguments[0])?;
      let Value::U64(milliseconds)=request.arguments[1] else{return Err(invalid("receive timeout requires u64 milliseconds"));};
      let at=Instant::now().checked_add(Duration::from_millis(milliseconds)).ok_or_else(||invalid("receive timeout overflow"))?;
      if state.last_direct_ref.as_ref().is_some_and(|last|last.reference==selected){
       let last=state.last_direct_ref.as_ref().unwrap();
       if last.arrived.is_some_and(|arr|arr>at){
        if unwrap{return Err(Fault::DeadlineExceeded);}
        return state.core.resume(request.ticket,Some(Value::Ok(Box::new(Value::None)))).map_err(|e|crate::async_actor::fault(&e));
       }
       if last.actor_type!=target_type||last.handler!=handler{
        return Err(invalid("receive reply schema differs; message retained at its original position"));
       }
       let last=state.last_direct_ref.take().unwrap();self.last_direct_ref_bytes.store(0,Ordering::Release);
       let reply=format_direct_receive_reply(last.result,unwrap)?;
       return state.core.resume(request.ticket,reply).map_err(|e|crate::async_actor::fault(&e));
      }
      if let Some(refs)=self.direct_refs.get(){
       let mut guard=lock(refs);
       if let Some(entry)=guard.entries.get_mut(&selected){
        if let Some((res,arrived))=entry.result.take(){
         if arrived>at{
          entry.result=Some((res,arrived));
          drop(guard);
          if unwrap{return Err(Fault::DeadlineExceeded);}
          return state.core.resume(request.ticket,Some(Value::Ok(Box::new(Value::None)))).map_err(|e|crate::async_actor::fault(&e));
         }
         if entry.actor_type!=target_type||entry.handler!=handler{
          entry.result=Some((res,arrived));
          drop(guard);
          return Err(invalid("receive reply schema differs; message retained at its original position"));
         }
         guard.remove_entry(&selected);
         drop(guard);
         let reply=format_direct_receive_reply(res,unwrap)?;
         return state.core.resume(request.ticket,reply).map_err(|e|crate::async_actor::fault(&e));
        }
        if milliseconds==0{
         drop(guard);
         if unwrap{return Err(Fault::DeadlineExceeded);}
         return state.core.resume(request.ticket,Some(Value::Ok(Box::new(Value::None)))).map_err(|e|crate::async_actor::fault(&e));
        }
        entry.waiting=true;
        drop(guard);
        let timer_res:Result<Option<WaitTicket>,Fault>=if milliseconds<86_400_000{
         (||->Result<Option<WaitTicket>,Fault>{
          let id=self.env.fresh_misc_id()?;
          let runnable:Arc<dyn Runnable>=Arc::new(WakeActor{actor:self.this.clone(),ticket:request.ticket,run_ready:false});
          let image=state.core.code_image();
          Ok(Some(self.env.waits.register_timer_for(self as *const Self as u64,id,image,runnable,at,state.core.current_deadline()).map_err(|e|invalid(format!("direct receive timer: {e:?}")))?))
         })()
        }else{Ok(None)};
        let timer=match timer_res{
         Ok(t)=>t,
         Err(fault)=>{
          if let Some(e)=lock(refs).entries.get_mut(&selected){e.waiting=false;}
          return Err(fault);
         }
        };
        state.direct_receive=Some(Box::new(DirectReceiveWait{reference:selected,actor_type:target_type,handler,unwrap,deadline:at,await_ticket:request.ticket,timer}));
        return Ok(());
       }
      }
     }
     if local_handle.is_direct_cancel_request(&request.callee){
      if request.arguments.is_empty(){return Err(Fault::InvalidValue("cancel_request expects 1 argument".into()));}
      let selected=parse_ref_value(&request.arguments[0])?;
      if state.last_direct_ref.as_ref().is_some_and(|last|last.reference==selected){
       state.last_direct_ref=None;self.last_direct_ref_bytes.store(0,Ordering::Release);
       return state.core.resume(request.ticket,Some(Value::Bool(true))).map_err(|e|crate::async_actor::fault(&e));
      }
      if let Some(refs)=self.direct_refs.get(){
       // Release the caller's Ref lock before notifying the target.
       let entry=lock(refs).remove_entry(&selected);
       if let Some(entry)=entry{
        entry.cancel();
        return state.core.resume(request.ticket,Some(Value::Bool(true))).map_err(|e|crate::async_actor::fault(&e));
       }
      }
     }
    }
   }
  }
  if request.callee==celc_async_mir::builtins::SLEEP_MS{
   let [Value::U64(milliseconds)]=request.arguments.as_slice() else{return Err(invalid("sleep_ms expects u64"));};
   if request.result_shape.is_some(){return Err(invalid("sleep_ms requires a void return"));}
   if *milliseconds==0{
    if state.core.current_deadline().is_some_and(|d|Instant::now()>=d){return Err(Fault::DeadlineExceeded);}
    state.core.resume(request.ticket,None).map_err(|e|crate::async_actor::fault(&e))?;
    return Ok(());
   }
  }
  if request.callee==celc_async_mir::builtins::SHUTDOWN_REQUESTED{
   if !request.arguments.is_empty()||request.result_shape.as_deref()!=Some(&celc_mir::sum_layout::ValueShape::Bool){
    return Err(invalid("process operation signature mismatch"));
   }
   if state.core.current_deadline().is_some_and(|d|Instant::now()>=d){return Err(Fault::DeadlineExceeded);}
   state.core.resume(request.ticket,Some(Value::Bool(self.env.process.requested()))).map_err(|e|crate::async_actor::fault(&e))?;
   return Ok(());
  }
  if standard_io&&request.callee==celc_async_mir::builtins::TCP_READ{
   if let [Value::U64(handle),Value::U64(limit)]=request.arguments.as_slice(){
    let handle=*handle;let limit=*limit as usize;
    if limit>0{
     if let Some(io)=self.env.io.as_ref(){
      if limit<=io.max_bytes() && Self::cached_direct_tcp(state,io,handle).is_some(){
        let outer_deadline=state.core.current_deadline();
        if let Some(d)=outer_deadline{
         if Instant::now()>=d{return Err(Fault::DeadlineExceeded);}
        }
        let actor_id=self.id;
        let read_ticket=to_direct_read_ticket(request.ticket);
        let mut ticket_armed=false;
        let mut armed_deadline:Option<Instant>=None;
        let timeout_dur=self.env.timeout;
        let res={
         let direct=&state.cached_direct_tcp.as_ref().unwrap().1;
         direct.try_read_or_arm_with(
          actor_id,
          limit,
          read_ticket,
          ||Arc::new(ActorDirectReadHook(self.this.clone())),
          ||{
           ticket_armed=true;
           self.arm_direct_read_ticket(read_ticket);
           let now=Instant::now();
           let dl=now.checked_add(timeout_dur).map(|t|outer_deadline.map_or(t,|at|at.min(t))).or(outer_deadline);
           armed_deadline=dl;
           dl
          },
          celc_mir::sum_layout::SharedBytes::from_slice_pooled,
         )
        };
        match res{
         cel_net::sockets::DirectReadArmWith::Immediate(bytes)=>{
          if ticket_armed{self.clear_direct_read_ticket();}
          self.mark_used_io();
          return state.core.resume(request.ticket,Some(Value::Ok(crate::box_value(Value::Bytes(bytes))))).map_err(|e|crate::async_actor::fault(&e));
         }
         cel_net::sockets::DirectReadArmWith::Armed=>{
          let direct=Arc::clone(&state.cached_direct_tcp.as_ref().unwrap().1);
          self.mark_used_io();
          state.direct_tcp_read=Some(Box::new(DirectTcpReadWait{
           await_ticket:request.ticket,
           handle,
           deadline:armed_deadline,
           kind:DirectTcpReadKind::Raw{direct,limit},
          }));
          return Ok(());
         }
         cel_net::sockets::DirectReadArmWith::Fallback=>{
          if ticket_armed{self.clear_direct_read_ticket();}
         }
        }
      }
     }
    }
   }
  }
  if standard_io&&matches!(request.callee.as_str(),celc_async_mir::builtins::TCP_READ_EXACT|celc_async_mir::builtins::TCP_READ_LINE|celc_async_mir::builtins::TCP_READ_UNTIL){
   let parsed_mode=match (request.callee.as_str(),request.arguments.as_slice(),request.result_shape.as_deref()){
    (celc_async_mir::builtins::TCP_READ_EXACT,[Value::U64(handle),Value::U64(limit)],Some(celc_mir::sum_layout::ValueShape::Result(ok,err)))
     if **ok==celc_mir::sum_layout::ValueShape::Binary&&**err==celc_mir::sum_layout::ValueShape::HeapText&&*limit>0
     =>Some((*handle,*limit as usize,cel_net::sockets::DirectReadMode::Exact)),
    (celc_async_mir::builtins::TCP_READ_LINE,[Value::U64(handle),Value::U64(limit)],Some(celc_mir::sum_layout::ValueShape::Result(ok,err)))
     if matches!(ok.as_ref(),celc_mir::sum_layout::ValueShape::Option(inner) if **inner==celc_mir::sum_layout::ValueShape::Binary)&&**err==celc_mir::sum_layout::ValueShape::HeapText&&*limit>0
     =>Some((*handle,*limit as usize,cel_net::sockets::DirectReadMode::Line)),
    (celc_async_mir::builtins::TCP_READ_UNTIL,[Value::U64(handle),Value::Bytes(delim),Value::U64(limit)],Some(celc_mir::sum_layout::ValueShape::Result(ok,err)))
     if matches!(ok.as_ref(),celc_mir::sum_layout::ValueShape::Option(inner) if **inner==celc_mir::sum_layout::ValueShape::Binary)&&**err==celc_mir::sum_layout::ValueShape::HeapText&&*limit>0&&!delim.is_empty()&&delim.len()<=8
     =>Some((*handle,*limit as usize,cel_net::sockets::DirectReadMode::Until(delim.as_slice().to_vec()))),
    _=>None,
   };
   if let Some((handle,limit,mode))=parsed_mode{
    if let Some(io)=self.env.io.as_ref(){
     if limit<=io.max_bytes(){
      if let Some(direct)=io.lookup_direct_tcp(handle){
       let now=Instant::now();
       let timeout=now.checked_add(self.env.timeout).ok_or_else(||invalid("await timeout overflow"))?;
       let deadline=state.core.current_deadline().map_or(timeout,|at|at.min(timeout));
       if now>=deadline{return Err(Fault::DeadlineExceeded);}
       let read_ticket=to_direct_read_ticket(request.ticket);
       self.arm_direct_read_ticket(read_ticket);
       let mut bytes=Vec::new();
       match direct.try_read_mode_or_arm(
        self.id,
        limit,
        &mode,
        &mut bytes,
        Some(deadline),
        read_ticket,
        ||Arc::new(ActorDirectReadHook(self.this.clone())),
       ){
        cel_net::sockets::DirectModeReadArm::Complete(opt)=>{
         self.clear_direct_read_ticket();
         self.mark_used_io();
         return state.core.resume_direct_io_reply(request.ticket,direct_mode_ok_reply(&mode,opt)).map_err(|e|crate::async_actor::fault(&e));
        }
        cel_net::sockets::DirectModeReadArm::Armed=>{
         self.mark_used_io();
         state.direct_tcp_read=Some(Box::new(DirectTcpReadWait{
          await_ticket:request.ticket,
          handle,
          deadline:Some(deadline),
          kind:DirectTcpReadKind::Mode(Box::new(DirectTcpModeWait{direct,mode,limit,bytes})),
         }));
         return Ok(());
        }
        cel_net::sockets::DirectModeReadArm::More=>{
         self.mark_used_io();
         self.direct_read_ready.store(DIRECT_READ_READABLE,Ordering::Release);
         state.direct_tcp_read=Some(Box::new(DirectTcpReadWait{
          await_ticket:request.ticket,
          handle,
          deadline:Some(deadline),
          kind:DirectTcpReadKind::Mode(Box::new(DirectTcpModeWait{direct,mode,limit,bytes})),
         }));
         return Ok(());
        }
        cel_net::sockets::DirectModeReadArm::Err(err)=>{
         self.clear_direct_read_ticket();
         self.mark_used_io();
         return state.core.resume_direct_io_reply(request.ticket,direct_mode_err_reply(&mode,err)).map_err(|e|crate::async_actor::fault(&e));
        }
        cel_net::sockets::DirectModeReadArm::Fallback=>{
         self.clear_direct_read_ticket();
        }
       }
      }
     }
    }
   }
  }
  if standard_io&&request.callee==celc_async_mir::builtins::TCP_WRITE{
   if let [Value::U64(handle),Value::Bytes(bytes)]=request.arguments.as_slice(){
    let handle=*handle;
    if let Some(io)=self.env.io.as_ref(){
     let max_bytes=io.max_bytes();
     if bytes.len()<=max_bytes && Self::cached_direct_tcp(state,io,handle).is_some(){
       let mut existing_partial=state.core.take_partial_write();
       let start_offset=match existing_partial.as_mut(){
        Some(partial)=>partial.disarm_for_direct(&state.cached_direct_tcp.as_ref().unwrap().1,bytes.len()),
        None=>Some(0),
       };
       if let Some(start_offset)=start_offset{
       let outer_deadline=state.core.current_deadline();
       if let Some(d)=outer_deadline{
        if Instant::now()>=d{
         if start_offset>0{state.cached_direct_tcp.as_ref().unwrap().1.poison_and_close_write();}
         return Err(Fault::DeadlineExceeded);
        }
       }
       let write_ticket=to_direct_read_ticket(request.ticket);
       let mut ticket_armed=false;
       let mut armed_deadline:Option<Instant>=None;
       let timeout_dur=self.env.timeout;
       let res={
        let direct=&state.cached_direct_tcp.as_ref().unwrap().1;
        direct.try_write_or_arm(
         self.id,
         bytes.as_slice(),
         start_offset,
         max_bytes,
         write_ticket,
         ||Arc::new(ActorDirectReadHook(self.this.clone())),
         ||{
          ticket_armed=true;
          self.arm_direct_read_ticket(write_ticket);
          let now=Instant::now();
          let dl=now.checked_add(timeout_dur).map(|t|outer_deadline.map_or(t,|at|at.min(t))).or(outer_deadline);
          armed_deadline=dl;
          dl
         },
        )
       };
       match res{
        cel_net::sockets::DirectWriteArm::Complete(written)=>{
         if ticket_armed{self.clear_direct_read_ticket();}
         self.mark_used_io();
         return state.core.resume(request.ticket,Some(Value::Ok(crate::box_value(Value::U64(written))))).map_err(|e|crate::async_actor::fault(&e));
        }
        cel_net::sockets::DirectWriteArm::Armed{written}=>{
         let direct=Arc::clone(&state.cached_direct_tcp.as_ref().unwrap().1);
         self.mark_used_io();
         state.direct_tcp_read=Some(Box::new(DirectTcpReadWait{
          await_ticket:request.ticket,
          handle,
          deadline:armed_deadline,
          kind:DirectTcpReadKind::Write(Box::new(DirectTcpWriteWait{direct,bytes:bytes.clone(),offset:written,max_bytes})),
         }));
         return Ok(());
        }
        cel_net::sockets::DirectWriteArm::More{written}=>{
         let direct=Arc::clone(&state.cached_direct_tcp.as_ref().unwrap().1);
         let now=Instant::now();
         let deadline=now.checked_add(timeout_dur).map(|t|outer_deadline.map_or(t,|at|at.min(t))).or(outer_deadline);
         self.mark_used_io();
         self.arm_direct_read_ticket(write_ticket);
         self.direct_read_ready.store(DIRECT_READ_READABLE,Ordering::Release);
         state.direct_tcp_read=Some(Box::new(DirectTcpReadWait{
          await_ticket:request.ticket,
          handle,
          deadline,
          kind:DirectTcpReadKind::Write(Box::new(DirectTcpWriteWait{direct,bytes:bytes.clone(),offset:written,max_bytes})),
         }));
         return Ok(());
        }
        cel_net::sockets::DirectWriteArm::Fallback{written}=>{
         if ticket_armed{self.clear_direct_read_ticket();}
         if written>0{
          let direct=&state.cached_direct_tcp.as_ref().unwrap().1;
          let partial=direct.make_partial_write(bytes.as_slice()[written..].to_vec(),bytes.len());
          state.core.set_partial_write(partial);
         }
        }
       }
       }else if let Some(partial)=existing_partial{
        state.core.set_partial_write(partial);
       }
     }
    }
   }
  }
  if standard_io&&request.callee==celc_async_mir::builtins::TCP_SET_NODELAY{
   if let [Value::U64(handle),Value::Bool(enabled)]=request.arguments.as_slice(){
    if let Some(celc_mir::sum_layout::ValueShape::Result(ok,err))=request.result_shape.as_deref(){
     if **ok==celc_mir::sum_layout::ValueShape::Bool&&**err==celc_mir::sum_layout::ValueShape::HeapText{
      let handle=*handle;
      if let Some(io)=self.env.io.as_ref(){
       if let Some(direct)=Self::cached_direct_tcp(state,io,handle){
        if !direct.is_closed()&&direct.owner_actor_id()==self.id{
         let val=match direct.set_nodelay_direct(*enabled){
          Ok(())=>Value::Ok(crate::box_value(Value::Bool(true))),
          Err(e)=>Value::Err(Box::new(Value::Text(e.to_string().chars().take(1024).collect()))),
         };
         self.mark_used_io();
         return state.core.resume(request.ticket,Some(val)).map_err(|e|crate::async_actor::fault(&e));
        }
       }
      }
     }
    }
   }
  }
  if standard_io&&request.callee==celc_async_mir::builtins::TCP_NODELAY{
   if let [Value::U64(handle)]=request.arguments.as_slice(){
    if let Some(celc_mir::sum_layout::ValueShape::Result(ok,err))=request.result_shape.as_deref(){
     if **ok==celc_mir::sum_layout::ValueShape::Bool&&**err==celc_mir::sum_layout::ValueShape::HeapText{
      let handle=*handle;
      if let Some(io)=self.env.io.as_ref(){
       if let Some(direct)=Self::cached_direct_tcp(state,io,handle){
        if !direct.is_closed()&&direct.owner_actor_id()==self.id{
         let val=match direct.nodelay_direct(){
          Ok(v)=>Value::Ok(Box::new(Value::Bool(v))),
          Err(e)=>Value::Err(Box::new(Value::Text(e.to_string().chars().take(1024).collect()))),
         };
         self.mark_used_io();
         return state.core.resume(request.ticket,Some(val)).map_err(|e|crate::async_actor::fault(&e));
        }
       }
      }
     }
    }
   }
  }
  if standard_io&&matches!(request.callee.as_str(),celc_async_mir::builtins::TCP_LOCAL_ADDR|celc_async_mir::builtins::TCP_PEER_ADDR){
   if let [Value::U64(handle)]=request.arguments.as_slice(){
    if let Some(celc_mir::sum_layout::ValueShape::Result(ok,err))=request.result_shape.as_deref(){
     if **ok==celc_mir::sum_layout::ValueShape::HeapText&&**err==celc_mir::sum_layout::ValueShape::HeapText{
      let handle=*handle;
      let peer=request.callee==celc_async_mir::builtins::TCP_PEER_ADDR;
      if let Some(io)=self.env.io.as_ref(){
       if let Some(direct)=Self::cached_direct_tcp(state,io,handle){
        if !direct.is_closed()&&direct.owner_actor_id()==self.id{
         let res=if peer{direct.peer_addr_direct()}else{direct.local_addr_direct()};
         let val=match res{
          Ok(addr)=>Value::Ok(Box::new(Value::Text(addr.to_string()))),
          Err(e)=>Value::Err(Box::new(Value::Text(e.to_string().chars().take(1024).collect()))),
         };
         self.mark_used_io();
         return state.core.resume(request.ticket,Some(val)).map_err(|e|crate::async_actor::fault(&e));
        }
       }else if !peer{
        if let Some(listener)=io.lookup_direct_listener(handle){
         if !listener.is_closed(){
          let val=match listener.local_addr_direct(){
           Ok(addr)=>Value::Ok(Box::new(Value::Text(addr.to_string()))),
           Err(e)=>Value::Err(Box::new(Value::Text(e.to_string().chars().take(1024).collect()))),
          };
          self.mark_used_io();
          return state.core.resume(request.ticket,Some(val)).map_err(|e|crate::async_actor::fault(&e));
         }
        }
       }
      }
     }
    }
   }
  }
  if standard_io&&request.callee==celc_async_mir::builtins::TCP_CLOSE{
   if let ([Value::U64(handle)],Some(celc_mir::sum_layout::ValueShape::Result(ok,err)))=(request.arguments.as_slice(),request.result_shape.as_deref()){
    if **ok==celc_mir::sum_layout::ValueShape::Bool&&**err==celc_mir::sum_layout::ValueShape::HeapText{
     let handle=*handle;
     if let Some(io)=self.env.io.as_ref(){
      if let Some(closed)=io.try_direct_close(handle){
       Self::remove_owned_direct_socket_in(state,handle);
       if state.cached_direct_tcp.as_ref().is_some_and(|(h,_)|*h==handle){state.cached_direct_tcp=None;}
       self.mark_used_io();
       return state.core.resume(request.ticket,Some(Value::Ok(crate::box_value(Value::Bool(closed))))).map_err(|e|crate::async_actor::fault(&e));
      }
     }
    }
   }
  }
  if standard_io&&matches!(request.callee.as_str(),celc_async_mir::builtins::TCP_ACCEPT|celc_async_mir::builtins::TCP_ACCEPT_SHUTDOWN){
   if let ([Value::U64(handle)],Some(celc_mir::sum_layout::ValueShape::Result(ok,err)))=(request.arguments.as_slice(),request.result_shape.as_deref()){
    if **ok==celc_mir::sum_layout::ValueShape::U64&&**err==celc_mir::sum_layout::ValueShape::HeapText{
     let handle=*handle;
     let observes_shutdown=request.callee==celc_async_mir::builtins::TCP_ACCEPT_SHUTDOWN;
     if let Some(io)=self.env.io.as_ref(){
      if let Some(listener)=io.lookup_direct_listener(handle){
       if observes_shutdown&&self.env.process.requested(){
        self.mark_used_io();
        return state.core.resume_direct_io_reply(request.ticket,crate::cranelift_jit::fiber::FiberIoReply::DirectU64(Err("service is shutting down".into()))).map_err(|e|crate::async_actor::fault(&e));
       }
       let control_turn=state.core.current_options().and_then(|options|options.shared).is_some_and(|budget|budget.is_control());
       let service_accept=observes_shutdown&&control_turn;
       let now=Instant::now();
       let deadline=if service_accept{
        state.core.current_deadline()
       }else{
        let timeout=now.checked_add(self.env.timeout).ok_or_else(||invalid("await timeout overflow"))?;
        Some(state.core.current_deadline().map_or(timeout,|at|at.min(timeout)))
       };
       if deadline.is_some_and(|dl|now>=dl){return Err(Fault::DeadlineExceeded);}
       let accept_ticket=to_direct_read_ticket(request.ticket);
       self.arm_direct_read_ticket(accept_ticket);
       match listener.try_accept_or_arm(self.id,deadline,accept_ticket,||Arc::new(ActorDirectReadHook(self.this.clone()))){
        cel_net::sockets::DirectAcceptArm::Immediate(stream,slot)=>{
         self.clear_direct_read_ticket();
         self.mark_used_io();
         if let Some(actor_arc)=self.this.upgrade(){
          let (new_handle,new_direct)=io.register_direct_accepted(stream,slot,&actor_arc,state.core.current_options());
          Self::push_owned_direct_socket_in(state,new_handle);
          state.cached_direct_tcp=Some((new_handle,new_direct));
          return state.core.resume_direct_io_reply(request.ticket,crate::cranelift_jit::fiber::FiberIoReply::DirectU64(Ok(new_handle))).map_err(|e|crate::async_actor::fault(&e));
         }
         return Err(Fault::Cancelled);
        }
        cel_net::sockets::DirectAcceptArm::Armed=>{
         self.mark_used_io();
         state.direct_tcp_read=Some(Box::new(DirectTcpReadWait{
          await_ticket:request.ticket,
          handle,
          deadline,
          kind:DirectTcpReadKind::Accept(Box::new(DirectTcpAcceptWait{listener,observes_shutdown})),
         }));
         return Ok(());
        }
        cel_net::sockets::DirectAcceptArm::Err(err)=>{
         self.clear_direct_read_ticket();
         self.mark_used_io();
         return state.core.resume_direct_io_reply(request.ticket,crate::cranelift_jit::fiber::FiberIoReply::DirectU64(Err(direct_mode_err_msg(err)))).map_err(|e|crate::async_actor::fault(&e));
        }
        cel_net::sockets::DirectAcceptArm::Fallback=>{
         self.clear_direct_read_ticket();
        }
       }
      }
     }
    }
   }
  }
  if standard_io&&request.callee==celc_async_mir::builtins::TCP_CONNECT{
   if let ([Value::Text(address)],Some(celc_mir::sum_layout::ValueShape::Result(ok,err)))=(request.arguments.as_slice(),request.result_shape.as_deref()){
    if **ok==celc_mir::sum_layout::ValueShape::U64&&**err==celc_mir::sum_layout::ValueShape::HeapText&&address.len()<=128&&!address.contains('\0'){
     if let Ok(addr)=address.parse::<std::net::SocketAddr>(){
      if let Some(io)=self.env.io.as_ref(){
       let now=Instant::now();
       let timeout=now.checked_add(self.env.timeout).ok_or_else(||invalid("await timeout overflow"))?;
       let deadline=state.core.current_deadline().map_or(timeout,|at|at.min(timeout));
       if now>=deadline{return Err(Fault::DeadlineExceeded);}
       let connect_ticket=to_direct_read_ticket(request.ticket);
       self.arm_direct_read_ticket(connect_ticket);
       match io.start_direct_connect(addr,self.id,Some(deadline),connect_ticket,||Arc::new(ActorDirectReadHook(self.this.clone()))){
        Ok(crate::std_io::DirectConnectStart::Connected(new_handle,direct))=>{
         self.clear_direct_read_ticket();
         self.mark_used_io();
         if let Some(actor_arc)=self.this.upgrade(){
          io.finish_direct_connect_owner(new_handle,&actor_arc,state.core.current_options());
          Self::push_owned_direct_socket_in(state,new_handle);
          state.cached_direct_tcp=Some((new_handle,direct));
          return state.core.resume_direct_io_reply(request.ticket,crate::cranelift_jit::fiber::FiberIoReply::DirectU64(Ok(new_handle))).map_err(|e|crate::async_actor::fault(&e));
         }
         io.abort_direct_connect(new_handle,&direct);
         return Err(Fault::Cancelled);
        }
        Ok(crate::std_io::DirectConnectStart::Armed(new_handle,direct))=>{
         self.mark_used_io();
         state.direct_tcp_read=Some(Box::new(DirectTcpReadWait{
          await_ticket:request.ticket,
          handle:new_handle,
          deadline:Some(deadline),
          kind:DirectTcpReadKind::Connect(direct),
         }));
         return Ok(());
        }
        Err(err)=>{
         self.clear_direct_read_ticket();
         self.mark_used_io();
         return state.core.resume_direct_io_reply(request.ticket,crate::cranelift_jit::fiber::FiberIoReply::DirectU64(Err(direct_mode_err_msg(err)))).map_err(|e|crate::async_actor::fault(&e));
        }
       }
      }
     }
    }
   }
  }
  if standard_io&&(request.callee==celc_async_mir::builtins::TLS_CONNECT||request.callee==celc_async_mir::builtins::TLS_CONNECT_CA){
   let parsed=match (request.callee.as_str(),request.arguments.as_slice()){
    (celc_async_mir::builtins::TLS_CONNECT,[Value::Text(address),Value::Text(name)])
     if address.len()<=128&&!address.contains('\0')&&name.len()<=253&&!name.contains('\0')=>Some((address.as_str(),name.as_str(),None)),
    (celc_async_mir::builtins::TLS_CONNECT_CA,[Value::Text(address),Value::Text(name),Value::Text(ca)])
     if address.len()<=128&&!address.contains('\0')&&name.len()<=253&&!name.contains('\0')&&ca.len()<=1024*1024=>Some((address.as_str(),name.as_str(),Some(ca.as_str()))),
    _=>None,
   };
   if let (Some((address,name,ca)),Some(celc_mir::sum_layout::ValueShape::Result(ok,err)))=(parsed,request.result_shape.as_deref()){
    if **ok==celc_mir::sum_layout::ValueShape::U64&&**err==celc_mir::sum_layout::ValueShape::HeapText{
     if let Ok(addr)=address.parse::<std::net::SocketAddr>(){
      if let Some(io)=self.env.io.as_ref(){
       let now=Instant::now();
       let timeout=now.checked_add(self.env.timeout).ok_or_else(||invalid("await timeout overflow"))?;
       let deadline=state.core.current_deadline().map_or(timeout,|at|at.min(timeout));
       if now>=deadline{return Err(Fault::DeadlineExceeded);}
       let connect_ticket=to_direct_read_ticket(request.ticket);
       self.arm_direct_read_ticket(connect_ticket);
       match io.start_direct_connect_tls(addr,name,ca,self.id,Some(deadline),connect_ticket,||Arc::new(ActorDirectReadHook(self.this.clone()))){
        Ok(crate::std_io::DirectConnectStart::Connected(new_handle,direct))=>{
         self.clear_direct_read_ticket();
         self.mark_used_io();
         if let Some(actor_arc)=self.this.upgrade(){
          io.finish_direct_connect_owner(new_handle,&actor_arc,state.core.current_options());
          Self::push_owned_direct_socket_in(state,new_handle);
          state.cached_direct_tcp=Some((new_handle,direct));
          return state.core.resume_direct_io_reply(request.ticket,crate::cranelift_jit::fiber::FiberIoReply::DirectU64(Ok(new_handle))).map_err(|e|crate::async_actor::fault(&e));
         }
         io.abort_direct_connect(new_handle,&direct);
         return Err(Fault::Cancelled);
        }
        Ok(crate::std_io::DirectConnectStart::Armed(new_handle,direct))=>{
         self.mark_used_io();
         state.direct_tcp_read=Some(Box::new(DirectTcpReadWait{
          await_ticket:request.ticket,
          handle:new_handle,
          deadline:Some(deadline),
          kind:DirectTcpReadKind::Connect(direct),
         }));
         return Ok(());
        }
        Err(err)=>{
         self.clear_direct_read_ticket();
         self.mark_used_io();
         return state.core.resume_direct_io_reply(request.ticket,crate::cranelift_jit::fiber::FiberIoReply::DirectU64(Err(direct_mode_err_msg(err)))).map_err(|e|crate::async_actor::fault(&e));
        }
       }
      }
     }
    }
   }
  }
  if standard_io&&request.callee=="std::udp::send"{
   if let Some(io)=self.env.io.as_ref(){
    if !io.is_closed(){
     if let Some(d)=state.core.current_deadline(){
      if Instant::now()>=d{return Err(Fault::DeadlineExceeded);}
     }
     if let ([Value::U64(handle),Value::Text(ip),Value::U64(port),Value::Bytes(data)],Some(shape))=(request.arguments.as_slice(),request.result_shape.as_deref()){
      if shape==udp_send_result_shape()&&data.len()<=io.max_bytes(){
       if let Some(udp)=io.lookup_direct_udp(*handle){
        let target=match (ip.parse::<std::net::IpAddr>(),u16::try_from(*port)){
         (Ok(addr),Ok(p))=>Ok(std::net::SocketAddr::new(addr,p)),
         (Err(_),_)=>Err("expected numeric IP address".to_string()),
         (_,Err(_))=>Err("port outside 0..65535".to_string()),
        };
        match target{
         Err(msg)=>{
          self.mark_used_io();
          return state.core.resume(request.ticket,Some(Value::Err(Box::new(Value::Text(msg))))).map_err(|e|crate::async_actor::fault(&e));
         }
         Ok(addr)=>{
          match udp.try_send_to(data,addr){
           Ok(n)=>{
            self.mark_used_io();
            return state.core.resume(request.ticket,Some(Value::Ok(Box::new(Value::U64(n as u64))))).map_err(|e|crate::async_actor::fault(&e));
           }
           Err(e) if e.kind()==std::io::ErrorKind::WouldBlock=>{}
           Err(e)=>{
            self.mark_used_io();
            return state.core.resume(request.ticket,Some(Value::Err(Box::new(Value::Text(e.to_string()))))).map_err(|e|crate::async_actor::fault(&e));
           }
          }
         }
        }
       }
      }
     }
    }
   }
  }
  if standard_io&&request.callee=="std::udp::recv"{
   if let Some(io)=self.env.io.as_ref(){
    if !io.is_closed(){
     if let Some(d)=state.core.current_deadline(){
      if Instant::now()>=d{return Err(Fault::DeadlineExceeded);}
     }
     if let ([Value::U64(handle),Value::U64(requested)],Some(shape))=(request.arguments.as_slice(),request.result_shape.as_deref()){
      if shape==udp_recv_result_shape(){
       let cap=io.max_bytes().min(65535);
       let limit_res=if *requested==0{
        Ok(cap)
       }else{
        usize::try_from(*requested).ok().filter(|n|*n<=cap).ok_or_else(||"UDP receive limit exceeds byte budget".to_string())
       };
       if let Some(udp)=io.lookup_direct_udp(*handle){
        match limit_res{
         Err(msg)=>{
          self.mark_used_io();
          return state.core.resume(request.ticket,Some(Value::Err(Box::new(Value::Text(msg))))).map_err(|e|crate::async_actor::fault(&e));
         }
         Ok(limit)=>{
          let read_ticket=to_direct_read_ticket(request.ticket);
          let timeout_dur=self.env.timeout;
          let outer_deadline=state.core.current_deadline();
          let mut ticket_armed=false;
          let mut armed_deadline:Option<Instant>=None;
          match udp.try_recv_or_arm_with(
           self.id,
           limit,
           read_ticket,
           ||Arc::new(ActorDirectReadHook(self.this.clone())),
           ||{
            ticket_armed=true;
            self.arm_direct_read_ticket(read_ticket);
            let now=Instant::now();
            let dl=now.checked_add(timeout_dur).map(|t|outer_deadline.map_or(t,|at|at.min(t))).or(outer_deadline);
            armed_deadline=dl;
            dl
           },
           celc_mir::sum_layout::SharedBytes::from_slice_pooled,
          ){
           cel_net::sockets::DirectUdpRecvArm::Immediate{from,bytes}=>{
            if ticket_armed{self.clear_direct_read_ticket();}
            self.mark_used_io();
            let val=Value::Ok(Box::new(Value::Record(vec![
             Value::Text(from.ip().to_string()),
             Value::U64(from.port().into()),
             Value::Bytes(bytes),
            ])));
            return state.core.resume(request.ticket,Some(val)).map_err(|e|crate::async_actor::fault(&e));
           }
           cel_net::sockets::DirectUdpRecvArm::Err(msg)=>{
            if ticket_armed{self.clear_direct_read_ticket();}
            self.mark_used_io();
            return state.core.resume(request.ticket,Some(Value::Err(Box::new(Value::Text(msg))))).map_err(|e|crate::async_actor::fault(&e));
           }
           cel_net::sockets::DirectUdpRecvArm::Armed=>{
            self.mark_used_io();
            state.direct_tcp_read=Some(Box::new(DirectTcpReadWait{
             await_ticket:request.ticket,
             handle:*handle,
             deadline:armed_deadline,
             kind:DirectTcpReadKind::UdpRecv(Box::new(DirectUdpRecvWait{udp,limit,requested:*requested})),
            }));
            return Ok(());
           }
           cel_net::sockets::DirectUdpRecvArm::Fallback=>{
            if ticket_armed{self.clear_direct_read_ticket();}
           }
          }
         }
        }
       }
      }
     }
    }
   }
  }
  if standard_io&&request.callee=="std::ws::send"{
   if let Some(io)=self.env.io.as_ref(){
    if !io.is_closed(){
     if let Some(d)=state.core.current_deadline(){
      if Instant::now()>=d{return Err(Fault::DeadlineExceeded);}
     }
     if let ([Value::U64(handle),Value::U64(opcode),Value::Bytes(body)],Some(shape))=(request.arguments.as_slice(),request.result_shape.as_deref()){
      if shape==ws_send_result_shape()&&body.len()<=io.max_bytes(){
       if let Some(session)=io.lookup_direct_ws(*handle,self.id){
        if let Some(res)=session.try_send_inline(*opcode,body.clone(),io.max_bytes()){
         self.mark_used_io();
         let val=match res{
          Ok(())=>Value::Ok(crate::box_value(Value::Bool(true))),
          Err(msg)=>{
           io.close_protocol_handle(*handle,"ws",self.id);
           Value::Err(Box::new(Value::Text(msg)))
          }
         };
         return state.core.resume(request.ticket,Some(val)).map_err(|e|crate::async_actor::fault(&e));
        }
       }
      }
     }
    }
   }
  }
  #[cfg(target_os="linux")]
  if standard_io&&request.callee=="std::ws::recv"{
   if let Some(io)=self.env.io.as_ref(){
    if !io.is_closed(){
     if let Some(d)=state.core.current_deadline(){
      if Instant::now()>=d{return Err(Fault::DeadlineExceeded);}
     }
     if let ([Value::U64(handle)],Some(shape))=(request.arguments.as_slice(),request.result_shape.as_deref()){
      if shape==ws_recv_result_shape(){
       if let Some(session)=io.lookup_direct_ws(*handle,self.id){
        let read_ticket=to_direct_read_ticket(request.ticket);
        let timeout_dur=self.env.timeout;
        let outer_deadline=state.core.current_deadline();
        let mut ticket_armed=false;
        let mut armed_deadline:Option<Instant>=None;
        match session.try_recv_or_arm(
         self.id,
         read_ticket,
         ||Arc::new(ActorDirectReadHook(self.this.clone())),
         ||{
          ticket_armed=true;
          self.arm_direct_read_ticket(read_ticket);
          let now=Instant::now();
          let dl=now.checked_add(timeout_dur).map(|t|outer_deadline.map_or(t,|at|at.min(t))).or(outer_deadline);
          armed_deadline=dl;
          dl
         },
        ){
         cel_net::sockets::DirectFdArm::Immediate(Ok((opcode,body)))=>{
          if ticket_armed{self.clear_direct_read_ticket();}
          if opcode==8{io.close_protocol_handle(*handle,"ws",self.id);}
          self.mark_used_io();
          let val=Value::Ok(Box::new(Value::Vector{
           elements:vec![Value::Bytes(vec![opcode].into()),Value::Bytes(body)].into(),
           capacity:2,
          }));
          return state.core.resume(request.ticket,Some(val)).map_err(|e|crate::async_actor::fault(&e));
         }
         cel_net::sockets::DirectFdArm::Immediate(Err(msg))=>{
          if ticket_armed{self.clear_direct_read_ticket();}
          io.close_protocol_handle(*handle,"ws",self.id);
          self.mark_used_io();
          return state.core.resume(request.ticket,Some(Value::Err(Box::new(Value::Text(msg))))).map_err(|e|crate::async_actor::fault(&e));
         }
         cel_net::sockets::DirectFdArm::Armed=>{
          self.mark_used_io();
          state.direct_tcp_read=Some(Box::new(DirectTcpReadWait{
           await_ticket:request.ticket,
           handle:*handle,
           deadline:armed_deadline,
           kind:DirectTcpReadKind::WsRecv(Box::new(DirectWsRecvWait{session})),
          }));
          return Ok(());
         }
         cel_net::sockets::DirectFdArm::Fallback=>{
          if ticket_armed{self.clear_direct_read_ticket();}
         }
        }
       }
      }
     }
    }
   }
  }
  let inline_proto=if standard_io{
   if celc_async_mir::builtins::protocol_signature(&request.callee).is_some(){
    Some((request.callee.as_str(),request.arguments.as_slice(),None))
   }else if let Some(base)=celc_async_mir::builtins::timeout_base(&request.callee){
    if celc_async_mir::builtins::protocol_signature(base).is_some(){
     if let Some(Value::U64(ms))=request.arguments.last(){
      if *ms>0{Some((base,&request.arguments[..request.arguments.len()-1],Some(*ms)))}else{None}
     }else{None}
    }else{None}
   }else{None}
  }else{None};
  if let Some((proto_callee,proto_args,timeout_ms))=inline_proto{
   if let Some(io)=self.env.io.as_ref(){
    let now=Instant::now();
    let actor_deadline=state.core.current_deadline();
    if let Some(d)=actor_deadline{
     if now>=d{return Err(Fault::DeadlineExceeded);}
    }
    if let Some(actor_arc)=self.this.upgrade(){
     let (deadline,deadline_is_fault)=if let Some(ms)=timeout_ms{
      let op_d=now.checked_add(Duration::from_millis(ms));
      match (actor_deadline,op_d){
       (Some(a),Some(o))=>(Some(a.min(o)),a<=o),
       (Some(a),None)=>(Some(a),true),
       (None,Some(o))=>(Some(o),false),
       (None,None)=>(None,false),
      }
     }else if matches!(proto_callee,"std::http2::accept_request"|"std::http3::accept_request"|"std::fs_watch::recv"){
      (actor_deadline,actor_deadline.is_some())
     }else{
      let def_d=now.checked_add(self.env.timeout);
      match (actor_deadline,def_d){
       (Some(a),Some(o))=>(Some(a.min(o)),a<=o),
       (Some(a),None)=>(Some(a),true),
       (None,Some(o))=>(Some(o),false),
       (None,None)=>(None,false),
      }
     };
     let can_direct_park=!self.cancel_pending.load(Ordering::Acquire);
     let ticket=to_direct_read_ticket(request.ticket);
     let mut armed=false;
     let outcome=io.try_protocol_inline_or_park(
      proto_callee,
      proto_args,
      request.result_shape.as_deref(),
      &actor_arc,
      state.core.current_options(),
      deadline,
      deadline_is_fault,
      can_direct_park,
      ||{
       armed=true;
       self.arm_direct_read_ticket(ticket);
       encode_direct_read_token(ticket.invocation,ticket.ordinal)
      },
     );
     match outcome{
      crate::std_io::ProtocolInlineOutcome::Ready(res)=>{
       if armed{self.clear_direct_read_ticket();}
       let val=res?;
       self.mark_used_io();
       return state.core.resume(request.ticket,Some(val)).map_err(|e|crate::async_actor::fault(&e));
      }
      crate::std_io::ProtocolInlineOutcome::Parked(slot)=>{
       self.mark_used_io();
       state.direct_tcp_read=Some(Box::new(DirectTcpReadWait{
        await_ticket:request.ticket,
        handle:0,
        deadline,
        kind:DirectTcpReadKind::Protocol(slot),
       }));
       return Ok(());
      }
      crate::std_io::ProtocolInlineOutcome::Fallback=>{
       if armed{self.clear_direct_read_ticket();}
      }
     }
    }
   }
  }
  if standard_io&&matches!(request.callee.as_str(),celc_async_mir::builtins::STORE_GET|celc_async_mir::builtins::STORE_READ){
   if let Some(io)=self.env.io.as_ref(){
    if let Some(d)=state.core.current_deadline(){
     if Instant::now()>=d{return Err(Fault::DeadlineExceeded);}
    }
    if let Some(res)=io.try_store_read_inline(&request.callee,&request.arguments,request.result_shape.as_deref()){
     let val=res?;
     self.mark_used_io();
     return state.core.resume(request.ticket,Some(val)).map_err(|e|crate::async_actor::fault(&e));
    }
   }
  }
  if standard_io&&request.callee==celc_async_mir::builtins::DNS_RESOLVE{
   if let Some(io)=self.env.io.as_ref(){
    if let Some(d)=state.core.current_deadline(){
     if Instant::now()>=d{return Err(Fault::DeadlineExceeded);}
    }
    if let Some(res)=io.try_dns_resolve_inline(&request.callee,&request.arguments,request.result_shape.as_deref()){
     let val=res?;
     self.mark_used_io();
     return state.core.resume(request.ticket,Some(val)).map_err(|e|crate::async_actor::fault(&e));
    }
   }
  }
  self.suspend_via_registry(state,request,standard_io,local_actor,mutex_wait)
 }
 fn suspend_via_registry(&self,state:&mut State,request:AwaitRequest,standard_io:bool,local_actor:bool,mutex_wait:bool)->Result<(),Fault>{
  let id=self.env.fresh_misc_id()?;let now=Instant::now();let image=state.core.code_image();
  let operation=celc_async_mir::builtins::timeout_base(&request.callee).unwrap_or(&request.callee);
  let run_ready=matches!(operation,celc_async_mir::builtins::TCP_READ_FRAMES|celc_async_mir::builtins::TCP_WRITE_FRAMES|celc_async_mir::builtins::TCP_READ|celc_async_mir::builtins::TCP_WRITE);
  let runnable:Arc<dyn Runnable>=Arc::new(WakeActor{actor:self.this.clone(),ticket:request.ticket,run_ready});
  let (ticket,source,business_io)=if request.callee==celc_async_mir::builtins::SLEEP_MS{
   let [Value::U64(milliseconds)]=request.arguments.as_slice() else{return Err(invalid("sleep_ms expects u64"));};
   if request.result_shape.is_some(){return Err(invalid("sleep_ms requires a void return"));}
   let at=now.checked_add(Duration::from_millis(*milliseconds)).ok_or_else(||invalid("timer overflow"))?;
   let ticket=self.env.waits.register_timer_for(self as *const Self as u64,id,Arc::clone(&image),runnable,at,state.core.current_deadline());
   (ticket,WaitSource::Timer(id),false)
  }else{
   let timeout=now.checked_add(self.env.timeout).ok_or_else(||invalid("await timeout overflow"))?;
   let receive=local_actor&&(request.callee.rsplit_once("_receive_").is_some_and(|(_,id)|id.parse::<u32>().is_ok())||request.callee.ends_with("_wait_any_0")||request.callee.ends_with("_wait_any_or_shutdown_0"));
   let control_turn=state.core.current_options().and_then(|options|options.shared).is_some_and(|budget|budget.is_control());
   let service_accept=request.callee==celc_async_mir::builtins::TCP_ACCEPT_SHUTDOWN&&control_turn;
   let fs_watch_idle=request.callee=="std::fs_watch::recv";
   let deadline=if mutex_wait||receive||service_accept||fs_watch_idle||request.callee==celc_async_mir::builtins::WAIT_SHUTDOWN||celc_async_mir::builtins::timeout_base(&request.callee).is_some(){state.core.current_deadline()}else{Some(state.core.current_deadline().map_or(timeout,|at|at.min(timeout)))};
   let source=WaitSource::Rpc((0x5543454c41574149u128<<64)|u128::from(id));
   (self.env.waits.register(source,Arc::clone(&image),runnable,deadline),source,standard_io&&!control_turn&&!fs_watch_idle)
  };
  let ticket=ticket.map_err(|error|invalid(format!("await registry: {error:?}")))?;
  let partial_write=state.core.take_partial_write();
  state.wait=Some(Box::new(Slot{ticket,await_ticket:request.ticket,source,business_io,result:request.result_shape.clone(),image}));
  if matches!(source,WaitSource::Rpc(_)){state.effect=Some(Box::new(request));state.partial_write=partial_write.map(Box::new);}
  if mutex_wait{
   let result=self.claim_effect(state).ok_or(Fault::Cancelled).and_then(|effect|self.env.concurrent.wait_mutex(effect));
   match result{Ok(true)=>self.env.waits.clock.notify(true),Ok(false)=>{},Err(fault)=>{self.retire_wait(state);return Err(fault);}}
  }
  if standard_io{
   self.mark_used_io();
   let effect=self.claim_effect(state).ok_or_else(||invalid("standard I/O wait expired before admission"));
   let result=effect.and_then(|effect|self.env.io.as_ref().unwrap().try_submit(effect).map_err(|(fault,_)|fault));
   if let Err(fault)=result{self.retire_wait(state);return Err(fault);}
  }
  if local_actor{
   let effect=self.claim_effect(state).ok_or_else(||invalid("local Actor wait expired before admission"));
   let result=effect.and_then(|effect|self.env.local.get().unwrap().try_submit(self.id,effect).map_err(|(fault,_)|fault));
   if let Err(fault)=result{self.retire_wait(state);return Err(fault);}
  }
  if state.effect.as_ref().is_some_and(|request|celc_async_mir::builtins::uses_host_driver(&request.callee)){
   let effect=self.claim_effect(state).ok_or(Fault::Cancelled)?;
   if let Err(fault)=self.env.code.submit(effect){self.retire_wait(state);return Err(fault);}
  }
  if state.effect.as_ref().is_some_and(|request|celc_async_mir::builtins::is_process(&request.callee)){
   let effect=self.claim_effect(state).ok_or_else(||invalid("process wait expired before admission"))?;
   match self.env.process.submit(effect){Ok(true)=>self.env.waits.clock.notify(true),Ok(false)=>{},Err(fault)=>{self.retire_wait(state);return Err(fault);}}
  }
  Ok(())
 }
 fn consume(&self,state:&mut State)->bool{
  if state.direct_tcp_read.is_some(){
   let ready=self.direct_read_ready.load(Ordering::Acquire);
   if ready==DIRECT_READ_WAIT{return false;}
   let slot=*state.direct_tcp_read.take().unwrap();
   self.clear_direct_read_ticket();
   match slot.kind{
    DirectTcpReadKind::Raw{direct,limit}=>{
     if ready==DIRECT_READ_TIMED_OUT{
      state.core.abort_current(Fault::DeadlineExceeded);
      return true;
     }
     if ready==DIRECT_READ_READABLE{
      let ticket=to_direct_read_ticket(slot.await_ticket);
      let mut ticket_armed=false;
      let slot_deadline=slot.deadline;
      match direct.try_read_or_arm_with(
       self.id,
       limit,
       ticket,
       ||Arc::new(ActorDirectReadHook(self.this.clone())),
       ||{ticket_armed=true;self.arm_direct_read_ticket(ticket);slot_deadline},
       celc_mir::sum_layout::SharedBytes::from_slice_pooled,
      ){
       cel_net::sockets::DirectReadArmWith::Immediate(bytes)=>{
        if ticket_armed{self.clear_direct_read_ticket();}
        if let Err(error)=state.core.resume_direct_tcp_bytes(slot.await_ticket,bytes){
         let fault=match error{crate::owned_async::Error::Cancelled=>Fault::Cancelled,
          crate::owned_async::Error::DeadlineExceeded=>Fault::DeadlineExceeded,
          crate::owned_async::Error::DepthExceeded=>Fault::DepthExceeded,
          crate::owned_async::Error::MemoryExceeded=>Fault::MemoryExceeded,
          crate::owned_async::Error::OutputExceeded=>Fault::OutputExceeded,
          other=>invalid(format!("await resume: {other:?}"))};
         state.core.abort_current(fault);
        }
        return true;
       }
       cel_net::sockets::DirectReadArmWith::Armed=>{
        state.direct_tcp_read=Some(Box::new(DirectTcpReadWait{kind:DirectTcpReadKind::Raw{direct,limit},..slot}));
        return false;
       }
       cel_net::sockets::DirectReadArmWith::Fallback=>{
        if ticket_armed{self.clear_direct_read_ticket();}
       }
      }
     }
     let request=AwaitRequest{
      ticket:slot.await_ticket,
      callee:celc_async_mir::builtins::TCP_READ.to_owned(),
      arguments:vec![Value::U64(slot.handle),Value::U64(limit as u64)],
      result_shape:Some(tcp_read_result_shape()),
     };
     if let Err(fault)=self.suspend_via_registry(state,request,true,false,false){
      state.core.abort_current(fault);
     }
     return false;
    }
    DirectTcpReadKind::Mode(mode_wait)=>{
     let DirectTcpModeWait{direct,mode,limit,mut bytes}=*mode_wait;
     if ready==DIRECT_READ_TIMED_OUT{
      if !bytes.is_empty(){direct.poison_and_close_write();}
      state.core.abort_current(Fault::DeadlineExceeded);
      return true;
     }
     if ready==DIRECT_READ_READABLE{
      let ticket=to_direct_read_ticket(slot.await_ticket);
      self.arm_direct_read_ticket(ticket);
      match direct.try_read_mode_or_arm(
       self.id,
       limit,
       &mode,
       &mut bytes,
       slot.deadline,
       ticket,
       ||Arc::new(ActorDirectReadHook(self.this.clone())),
      ){
       cel_net::sockets::DirectModeReadArm::Complete(opt)=>{
        self.clear_direct_read_ticket();
        if let Err(error)=state.core.resume_direct_io_reply(slot.await_ticket,direct_mode_ok_reply(&mode,opt)){
         let fault=match error{crate::owned_async::Error::Cancelled=>Fault::Cancelled,
          crate::owned_async::Error::DeadlineExceeded=>Fault::DeadlineExceeded,
          crate::owned_async::Error::DepthExceeded=>Fault::DepthExceeded,
          crate::owned_async::Error::MemoryExceeded=>Fault::MemoryExceeded,
          crate::owned_async::Error::OutputExceeded=>Fault::OutputExceeded,
          other=>invalid(format!("await resume: {other:?}"))};
         state.core.abort_current(fault);
        }
        return true;
       }
       cel_net::sockets::DirectModeReadArm::Armed=>{
        state.direct_tcp_read=Some(Box::new(DirectTcpReadWait{kind:DirectTcpReadKind::Mode(Box::new(DirectTcpModeWait{direct,mode,limit,bytes})),..slot}));
        return false;
       }
       cel_net::sockets::DirectModeReadArm::More=>{
        self.direct_read_ready.store(DIRECT_READ_READABLE,Ordering::Release);
        state.direct_tcp_read=Some(Box::new(DirectTcpReadWait{kind:DirectTcpReadKind::Mode(Box::new(DirectTcpModeWait{direct,mode,limit,bytes})),..slot}));
        return false;
       }
       cel_net::sockets::DirectModeReadArm::Err(err)=>{
        self.clear_direct_read_ticket();
        if let Err(error)=state.core.resume_direct_io_reply(slot.await_ticket,direct_mode_err_reply(&mode,err)){
         let fault=match error{crate::owned_async::Error::Cancelled=>Fault::Cancelled,
          crate::owned_async::Error::DeadlineExceeded=>Fault::DeadlineExceeded,
          crate::owned_async::Error::DepthExceeded=>Fault::DepthExceeded,
          crate::owned_async::Error::MemoryExceeded=>Fault::MemoryExceeded,
          crate::owned_async::Error::OutputExceeded=>Fault::OutputExceeded,
          other=>invalid(format!("await resume: {other:?}"))};
         state.core.abort_current(fault);
        }
        return true;
       }
       cel_net::sockets::DirectModeReadArm::Fallback=>{
        self.clear_direct_read_ticket();
       }
      }
     }
     if !bytes.is_empty(){
      direct.poison_and_close_write();
      let err=std::io::Error::new(std::io::ErrorKind::BrokenPipe,"socket closed");
      if let Err(error)=state.core.resume_direct_io_reply(slot.await_ticket,direct_mode_err_reply(&mode,err)){
       let fault=match error{crate::owned_async::Error::Cancelled=>Fault::Cancelled,
        crate::owned_async::Error::DeadlineExceeded=>Fault::DeadlineExceeded,
        crate::owned_async::Error::DepthExceeded=>Fault::DepthExceeded,
        crate::owned_async::Error::MemoryExceeded=>Fault::MemoryExceeded,
        crate::owned_async::Error::OutputExceeded=>Fault::OutputExceeded,
        other=>invalid(format!("await resume: {other:?}"))};
       state.core.abort_current(fault);
      }
      return true;
     }
     let (callee,arguments,result_shape)=match mode{
      cel_net::sockets::DirectReadMode::Exact=>(
       celc_async_mir::builtins::TCP_READ_EXACT.to_owned(),
       vec![Value::U64(slot.handle),Value::U64(limit as u64)],
       Some(tcp_read_result_shape()),
      ),
      cel_net::sockets::DirectReadMode::Line=>(
       celc_async_mir::builtins::TCP_READ_LINE.to_owned(),
       vec![Value::U64(slot.handle),Value::U64(limit as u64)],
       Some(tcp_opt_binary_result_shape()),
      ),
      cel_net::sockets::DirectReadMode::Until(delim)=>(
       celc_async_mir::builtins::TCP_READ_UNTIL.to_owned(),
       vec![Value::U64(slot.handle),Value::Bytes(celc_mir::sum_layout::SharedBytes::from_vec(delim)),Value::U64(limit as u64)],
       Some(tcp_opt_binary_result_shape()),
      ),
     };
     let request=AwaitRequest{ticket:slot.await_ticket,callee,arguments,result_shape};
     if let Err(fault)=self.suspend_via_registry(state,request,true,false,false){
      state.core.abort_current(fault);
     }
     return false;
    }
    DirectTcpReadKind::Write(write_wait)=>{
     let DirectTcpWriteWait{direct,bytes,offset,max_bytes}=*write_wait;
     if ready==DIRECT_READ_TIMED_OUT{
      if offset>0{direct.poison_and_close_write();}
      state.core.abort_current(Fault::DeadlineExceeded);
      return true;
     }
     let mut fallback_written=offset;
     if ready==DIRECT_READ_READABLE{
      let ticket=to_direct_read_ticket(slot.await_ticket);
      let mut ticket_armed=false;
      let dl=slot.deadline;
      match direct.try_write_or_arm(
       self.id,
       bytes.as_slice(),
       offset,
       max_bytes,
       ticket,
       ||Arc::new(ActorDirectReadHook(self.this.clone())),
       ||{ticket_armed=true;self.arm_direct_read_ticket(ticket);dl},
      ){
       cel_net::sockets::DirectWriteArm::Complete(written)=>{
        if ticket_armed{self.clear_direct_read_ticket();}
        if let Err(error)=state.core.resume_direct_io_reply(slot.await_ticket,crate::cranelift_jit::fiber::FiberIoReply::DirectU64(Ok(written))){
         let fault=match error{crate::owned_async::Error::Cancelled=>Fault::Cancelled,
          crate::owned_async::Error::DeadlineExceeded=>Fault::DeadlineExceeded,
          crate::owned_async::Error::DepthExceeded=>Fault::DepthExceeded,
          crate::owned_async::Error::MemoryExceeded=>Fault::MemoryExceeded,
          crate::owned_async::Error::OutputExceeded=>Fault::OutputExceeded,
          other=>invalid(format!("await resume: {other:?}"))};
         state.core.abort_current(fault);
        }
        return true;
       }
       cel_net::sockets::DirectWriteArm::Armed{written}=>{
        state.direct_tcp_read=Some(Box::new(DirectTcpReadWait{
         kind:DirectTcpReadKind::Write(Box::new(DirectTcpWriteWait{direct,bytes,offset:written,max_bytes})),
         ..slot
        }));
        return false;
       }
       cel_net::sockets::DirectWriteArm::More{written}=>{
        if !ticket_armed{self.arm_direct_read_ticket(ticket);}
        self.direct_read_ready.store(DIRECT_READ_READABLE,Ordering::Release);
        state.direct_tcp_read=Some(Box::new(DirectTcpReadWait{
         kind:DirectTcpReadKind::Write(Box::new(DirectTcpWriteWait{direct,bytes,offset:written,max_bytes})),
         ..slot
        }));
        return false;
       }
       cel_net::sockets::DirectWriteArm::Fallback{written}=>{
        if ticket_armed{self.clear_direct_read_ticket();}
        fallback_written=written;
       }
      }
     }
     if fallback_written>0{
      let partial=direct.make_partial_write(bytes.as_slice()[fallback_written..].to_vec(),bytes.len());
      state.core.set_partial_write(partial);
     }
     let request=AwaitRequest{
      ticket:slot.await_ticket,
      callee:celc_async_mir::builtins::TCP_WRITE.to_owned(),
      arguments:vec![Value::U64(slot.handle),Value::Bytes(bytes)],
      result_shape:Some(tcp_write_result_shape()),
     };
     if let Err(fault)=self.suspend_via_registry(state,request,true,false,false){
      state.core.abort_current(fault);
     }
     return false;
    }
    DirectTcpReadKind::Connect(direct)=>{
     let Some(io)=self.env.io.as_ref() else{
      direct.close_now();
      state.core.abort_current(Fault::Cancelled);
      return true;
     };
     if ready==DIRECT_READ_TIMED_OUT{
      io.abort_direct_connect(slot.handle,&direct);
      state.core.abort_current(Fault::DeadlineExceeded);
      return true;
     }
     if ready==DIRECT_READ_READABLE{
      let ticket=to_direct_read_ticket(slot.await_ticket);
      self.arm_direct_read_ticket(ticket);
      match direct.resume_direct_connect(slot.deadline,ticket){
       cel_net::sockets::DirectConnectResume::Connected=>{
        self.clear_direct_read_ticket();
        if let Some(actor_arc)=self.this.upgrade(){
         io.finish_direct_connect_owner(slot.handle,&actor_arc,state.core.current_options());
         Self::push_owned_direct_socket_in(state,slot.handle);
         state.cached_direct_tcp=Some((slot.handle,direct));
         if let Err(error)=state.core.resume_direct_io_reply(slot.await_ticket,crate::cranelift_jit::fiber::FiberIoReply::DirectU64(Ok(slot.handle))){
          Self::remove_owned_direct_socket_in(state,slot.handle);
          if state.cached_direct_tcp.as_ref().is_some_and(|(h,_)|*h==slot.handle){state.cached_direct_tcp=None;}
          let _=io.try_direct_close(slot.handle);
          let fault=match error{crate::owned_async::Error::Cancelled=>Fault::Cancelled,
           crate::owned_async::Error::DeadlineExceeded=>Fault::DeadlineExceeded,
           crate::owned_async::Error::DepthExceeded=>Fault::DepthExceeded,
           crate::owned_async::Error::MemoryExceeded=>Fault::MemoryExceeded,
           crate::owned_async::Error::OutputExceeded=>Fault::OutputExceeded,
           other=>invalid(format!("await resume: {other:?}"))};
          state.core.abort_current(fault);
         }
        }else{
         io.abort_direct_connect(slot.handle,&direct);
         state.core.abort_current(Fault::Cancelled);
        }
        return true;
       }
       cel_net::sockets::DirectConnectResume::Armed=>{
        state.direct_tcp_read=Some(Box::new(DirectTcpReadWait{kind:DirectTcpReadKind::Connect(direct),..slot}));
        return false;
       }
       cel_net::sockets::DirectConnectResume::Err(err)=>{
        self.clear_direct_read_ticket();
        io.abort_direct_connect(slot.handle,&direct);
        if let Err(error)=state.core.resume_direct_io_reply(slot.await_ticket,crate::cranelift_jit::fiber::FiberIoReply::DirectU64(Err(direct_mode_err_msg(err)))){
         let fault=match error{crate::owned_async::Error::Cancelled=>Fault::Cancelled,
          crate::owned_async::Error::DeadlineExceeded=>Fault::DeadlineExceeded,
          crate::owned_async::Error::DepthExceeded=>Fault::DepthExceeded,
          crate::owned_async::Error::MemoryExceeded=>Fault::MemoryExceeded,
          crate::owned_async::Error::OutputExceeded=>Fault::OutputExceeded,
          other=>invalid(format!("await resume: {other:?}"))};
         state.core.abort_current(fault);
        }
        return true;
       }
      }
     }
     io.abort_direct_connect(slot.handle,&direct);
     let err=std::io::Error::new(std::io::ErrorKind::Interrupted,"socket closed or operation cancelled");
     if let Err(error)=state.core.resume_direct_io_reply(slot.await_ticket,crate::cranelift_jit::fiber::FiberIoReply::DirectU64(Err(direct_mode_err_msg(err)))){
      let fault=match error{crate::owned_async::Error::Cancelled=>Fault::Cancelled,
       crate::owned_async::Error::DeadlineExceeded=>Fault::DeadlineExceeded,
       crate::owned_async::Error::DepthExceeded=>Fault::DepthExceeded,
       crate::owned_async::Error::MemoryExceeded=>Fault::MemoryExceeded,
       crate::owned_async::Error::OutputExceeded=>Fault::OutputExceeded,
       other=>invalid(format!("await resume: {other:?}"))};
      state.core.abort_current(fault);
     }
     return true;
    }
    DirectTcpReadKind::Accept(accept_wait)=>{
     let DirectTcpAcceptWait{listener,observes_shutdown}=*accept_wait;
     if ready==DIRECT_READ_TIMED_OUT{
      state.core.abort_current(Fault::DeadlineExceeded);
      return true;
     }
     if observes_shutdown&&self.env.process.requested(){
      if let Err(error)=state.core.resume_direct_io_reply(slot.await_ticket,crate::cranelift_jit::fiber::FiberIoReply::DirectU64(Err("service is shutting down".into()))){
       let fault=match error{crate::owned_async::Error::Cancelled=>Fault::Cancelled,
        crate::owned_async::Error::DeadlineExceeded=>Fault::DeadlineExceeded,
        crate::owned_async::Error::DepthExceeded=>Fault::DepthExceeded,
        crate::owned_async::Error::MemoryExceeded=>Fault::MemoryExceeded,
        crate::owned_async::Error::OutputExceeded=>Fault::OutputExceeded,
        other=>invalid(format!("await resume: {other:?}"))};
       state.core.abort_current(fault);
      }
      return true;
     }
     if ready==DIRECT_READ_READABLE{
      let ticket=to_direct_read_ticket(slot.await_ticket);
      self.arm_direct_read_ticket(ticket);
      match listener.try_accept_or_arm(self.id,slot.deadline,ticket,||Arc::new(ActorDirectReadHook(self.this.clone()))){
       cel_net::sockets::DirectAcceptArm::Immediate(stream,s_slot)=>{
        self.clear_direct_read_ticket();
        if let (Some(io),Some(actor_arc))=(self.env.io.as_ref(),self.this.upgrade()){
         let (new_handle,new_direct)=io.register_direct_accepted(stream,s_slot,&actor_arc,state.core.current_options());
         Self::push_owned_direct_socket_in(state,new_handle);
         state.cached_direct_tcp=Some((new_handle,new_direct));
         if let Err(error)=state.core.resume_direct_io_reply(slot.await_ticket,crate::cranelift_jit::fiber::FiberIoReply::DirectU64(Ok(new_handle))){
          Self::remove_owned_direct_socket_in(state,new_handle);
          if state.cached_direct_tcp.as_ref().is_some_and(|(h,_)|*h==new_handle){state.cached_direct_tcp=None;}
          let _=io.try_direct_close(new_handle);
          let fault=match error{crate::owned_async::Error::Cancelled=>Fault::Cancelled,
           crate::owned_async::Error::DeadlineExceeded=>Fault::DeadlineExceeded,
           crate::owned_async::Error::DepthExceeded=>Fault::DepthExceeded,
           crate::owned_async::Error::MemoryExceeded=>Fault::MemoryExceeded,
           crate::owned_async::Error::OutputExceeded=>Fault::OutputExceeded,
           other=>invalid(format!("await resume: {other:?}"))};
          state.core.abort_current(fault);
         }
        }else{
         state.core.abort_current(Fault::Cancelled);
        }
        return true;
       }
       cel_net::sockets::DirectAcceptArm::Armed=>{
        state.direct_tcp_read=Some(Box::new(DirectTcpReadWait{kind:DirectTcpReadKind::Accept(Box::new(DirectTcpAcceptWait{listener,observes_shutdown})),..slot}));
        return false;
       }
       cel_net::sockets::DirectAcceptArm::Err(err)=>{
        self.clear_direct_read_ticket();
        if let Err(error)=state.core.resume_direct_io_reply(slot.await_ticket,crate::cranelift_jit::fiber::FiberIoReply::DirectU64(Err(direct_mode_err_msg(err)))){
         let fault=match error{crate::owned_async::Error::Cancelled=>Fault::Cancelled,
          crate::owned_async::Error::DeadlineExceeded=>Fault::DeadlineExceeded,
          crate::owned_async::Error::DepthExceeded=>Fault::DepthExceeded,
          crate::owned_async::Error::MemoryExceeded=>Fault::MemoryExceeded,
          crate::owned_async::Error::OutputExceeded=>Fault::OutputExceeded,
          other=>invalid(format!("await resume: {other:?}"))};
         state.core.abort_current(fault);
        }
        return true;
       }
       cel_net::sockets::DirectAcceptArm::Fallback=>{
        self.clear_direct_read_ticket();
       }
      }
     }
     let callee=if observes_shutdown{celc_async_mir::builtins::TCP_ACCEPT_SHUTDOWN}else{celc_async_mir::builtins::TCP_ACCEPT};
     let request=AwaitRequest{
      ticket:slot.await_ticket,
      callee:callee.to_owned(),
      arguments:vec![Value::U64(slot.handle)],
      result_shape:Some(tcp_write_result_shape()),
     };
     if let Err(fault)=self.suspend_via_registry(state,request,true,false,false){
      state.core.abort_current(fault);
     }
     return false;
    }
    DirectTcpReadKind::Protocol(proto_slot)=>{
     if ready==DIRECT_READ_TIMED_OUT{
      proto_slot.cancel();
      state.core.abort_current(Fault::DeadlineExceeded);
      return true;
     }
     let res=proto_slot.take_result().unwrap_or_else(||Err("protocol operation cancelled".into()));
     let val=match res{
      Ok(v)=>Value::Ok(crate::box_value(v)),
      Err(msg)=>Value::Err(crate::box_value(Value::Text(msg))),
     };
     if let Err(error)=state.core.resume(slot.await_ticket,Some(val)){
      let fault=match error{crate::owned_async::Error::Cancelled=>Fault::Cancelled,
       crate::owned_async::Error::DeadlineExceeded=>Fault::DeadlineExceeded,
       crate::owned_async::Error::DepthExceeded=>Fault::DepthExceeded,
       crate::owned_async::Error::MemoryExceeded=>Fault::MemoryExceeded,
       crate::owned_async::Error::OutputExceeded=>Fault::OutputExceeded,
       other=>invalid(format!("await resume: {other:?}"))};
      state.core.abort_current(fault);
     }
     return true;
    }
    DirectTcpReadKind::UdpRecv(udp_wait)=>{
     if ready==DIRECT_READ_TIMED_OUT{
      state.core.abort_current(Fault::DeadlineExceeded);
      return true;
     }
     let DirectUdpRecvWait{udp,limit,requested}=*udp_wait;
     if ready==DIRECT_READ_READABLE{
      let ticket=to_direct_read_ticket(slot.await_ticket);
      let mut ticket_armed=false;
      let slot_deadline=slot.deadline;
      match udp.try_recv_or_arm_with(
       self.id,
       limit,
       ticket,
       ||Arc::new(ActorDirectReadHook(self.this.clone())),
       ||{ticket_armed=true;self.arm_direct_read_ticket(ticket);slot_deadline},
       celc_mir::sum_layout::SharedBytes::from_slice_pooled,
      ){
       cel_net::sockets::DirectUdpRecvArm::Immediate{from,bytes}=>{
        if ticket_armed{self.clear_direct_read_ticket();}
        let rep=crate::cranelift_jit::fiber::FiberIoReply::DirectUdpPacket(Ok((
         from.ip().to_string(),
         from.port().into(),
         bytes,
        )));
        if let Err(error)=state.core.resume_direct_io_reply(slot.await_ticket,rep){
         let fault=match error{crate::owned_async::Error::Cancelled=>Fault::Cancelled,
          crate::owned_async::Error::DeadlineExceeded=>Fault::DeadlineExceeded,
          crate::owned_async::Error::DepthExceeded=>Fault::DepthExceeded,
          crate::owned_async::Error::MemoryExceeded=>Fault::MemoryExceeded,
          crate::owned_async::Error::OutputExceeded=>Fault::OutputExceeded,
          other=>invalid(format!("await resume: {other:?}"))};
         state.core.abort_current(fault);
        }
        return true;
       }
       cel_net::sockets::DirectUdpRecvArm::Err(msg)=>{
        if ticket_armed{self.clear_direct_read_ticket();}
        if let Err(error)=state.core.resume_direct_io_reply(slot.await_ticket,crate::cranelift_jit::fiber::FiberIoReply::DirectUdpPacket(Err(msg))){
         let fault=match error{crate::owned_async::Error::Cancelled=>Fault::Cancelled,
          crate::owned_async::Error::DeadlineExceeded=>Fault::DeadlineExceeded,
          crate::owned_async::Error::DepthExceeded=>Fault::DepthExceeded,
          crate::owned_async::Error::MemoryExceeded=>Fault::MemoryExceeded,
          crate::owned_async::Error::OutputExceeded=>Fault::OutputExceeded,
          other=>invalid(format!("await resume: {other:?}"))};
         state.core.abort_current(fault);
        }
        return true;
       }
       cel_net::sockets::DirectUdpRecvArm::Armed=>{
        state.direct_tcp_read=Some(Box::new(DirectTcpReadWait{
         kind:DirectTcpReadKind::UdpRecv(Box::new(DirectUdpRecvWait{udp,limit,requested})),
         ..slot
        }));
        return false;
       }
       cel_net::sockets::DirectUdpRecvArm::Fallback=>{
        if ticket_armed{self.clear_direct_read_ticket();}
       }
      }
     }
     let request=AwaitRequest{
      ticket:slot.await_ticket,
      callee:"std::udp::recv".to_owned(),
      arguments:vec![Value::U64(slot.handle),Value::U64(requested)],
      result_shape:Some(Arc::new(udp_recv_result_shape().clone())),
     };
     if let Err(fault)=self.suspend_via_registry(state,request,true,false,false){
      state.core.abort_current(fault);
     }
     return false;
    }
    #[cfg(target_os="linux")]
    DirectTcpReadKind::WsRecv(ws_wait)=>{
     if ready==DIRECT_READ_TIMED_OUT{
      state.core.abort_current(Fault::DeadlineExceeded);
      return true;
     }
     let DirectWsRecvWait{session}=*ws_wait;
     if ready==DIRECT_READ_READABLE{
      let ticket=to_direct_read_ticket(slot.await_ticket);
      let mut ticket_armed=false;
      let slot_deadline=slot.deadline;
      match session.try_recv_or_arm(
       self.id,
       ticket,
       ||Arc::new(ActorDirectReadHook(self.this.clone())),
       ||{ticket_armed=true;self.arm_direct_read_ticket(ticket);slot_deadline},
      ){
       cel_net::sockets::DirectFdArm::Immediate(Ok((opcode,body)))=>{
        if ticket_armed{self.clear_direct_read_ticket();}
        if opcode==8{
         if let Some(io)=self.env.io.as_ref(){io.close_protocol_handle(slot.handle,"ws",self.id);}
        }
        let rep=crate::cranelift_jit::fiber::FiberIoReply::DirectVecBytes(Ok(vec![
         vec![opcode].into(),
         body,
        ]));
        if let Err(error)=state.core.resume_direct_io_reply(slot.await_ticket,rep){
         let fault=match error{crate::owned_async::Error::Cancelled=>Fault::Cancelled,
          crate::owned_async::Error::DeadlineExceeded=>Fault::DeadlineExceeded,
          crate::owned_async::Error::DepthExceeded=>Fault::DepthExceeded,
          crate::owned_async::Error::MemoryExceeded=>Fault::MemoryExceeded,
          crate::owned_async::Error::OutputExceeded=>Fault::OutputExceeded,
          other=>invalid(format!("await resume: {other:?}"))};
         state.core.abort_current(fault);
        }
        return true;
       }
       cel_net::sockets::DirectFdArm::Immediate(Err(msg))=>{
        if ticket_armed{self.clear_direct_read_ticket();}
        if let Some(io)=self.env.io.as_ref(){io.close_protocol_handle(slot.handle,"ws",self.id);}
        if let Err(error)=state.core.resume_direct_io_reply(slot.await_ticket,crate::cranelift_jit::fiber::FiberIoReply::DirectVecBytes(Err(msg))){
         let fault=match error{crate::owned_async::Error::Cancelled=>Fault::Cancelled,
          crate::owned_async::Error::DeadlineExceeded=>Fault::DeadlineExceeded,
          crate::owned_async::Error::DepthExceeded=>Fault::DepthExceeded,
          crate::owned_async::Error::MemoryExceeded=>Fault::MemoryExceeded,
          crate::owned_async::Error::OutputExceeded=>Fault::OutputExceeded,
          other=>invalid(format!("await resume: {other:?}"))};
         state.core.abort_current(fault);
        }
        return true;
       }
       cel_net::sockets::DirectFdArm::Armed=>{
        state.direct_tcp_read=Some(Box::new(DirectTcpReadWait{
         kind:DirectTcpReadKind::WsRecv(Box::new(DirectWsRecvWait{session})),
         ..slot
        }));
        return false;
       }
       cel_net::sockets::DirectFdArm::Fallback=>{
        if ticket_armed{self.clear_direct_read_ticket();}
       }
      }
     }
     let request=AwaitRequest{
      ticket:slot.await_ticket,
      callee:"std::ws::recv".to_owned(),
      arguments:vec![Value::U64(slot.handle)],
      result_shape:Some(Arc::new(ws_recv_result_shape().clone())),
     };
     if let Err(fault)=self.suspend_via_registry(state,request,true,false,false){
      state.core.abort_current(fault);
     }
     return false;
    }
   }
  }
  if let Some(wait)=state.direct_receive.as_ref(){
   let timer_event=wait.timer.and_then(|t|self.env.waits.take_ready(t)).map(|d|d.event);
   let turn_expired=state.core.current_deadline().is_some_and(|d|Instant::now()>=d);
   let outcome=if let Some(refs)=self.direct_refs.get(){
    let mut guard=lock(refs);
    if let Some(entry)=guard.entries.get_mut(&wait.reference){
     if let Some((res,arrived))=entry.result.take(){
      if arrived>wait.deadline{
       entry.result=Some((res,arrived));
       entry.waiting=false;
       Some(if wait.unwrap{Err(Fault::DeadlineExceeded)}else{Ok(Some(Value::Ok(Box::new(Value::None))))})
      }else if entry.actor_type!=wait.actor_type||entry.handler!=wait.handler{
       entry.result=Some((res,arrived));
       entry.waiting=false;
       Some(Err(invalid("receive reply schema differs; message retained at its original position")))
      }else{
       guard.remove_entry(&wait.reference);
       Some(format_direct_receive_reply(res,wait.unwrap))
      }
     }else if matches!(timer_event,Some(WaitEvent::Deadline))||turn_expired{
      entry.waiting=false;
      Some(Err(Fault::DeadlineExceeded))
     }else if matches!(timer_event,Some(WaitEvent::Cancelled)){
      entry.waiting=false;
      Some(Err(Fault::Cancelled))
     }else if matches!(timer_event,Some(WaitEvent::Timer))||Instant::now()>=wait.deadline{
      entry.waiting=false;
      Some(if wait.unwrap{Err(Fault::DeadlineExceeded)}else{Ok(Some(Value::Ok(Box::new(Value::None))))})
     }else{None}
    }else{
     Some(Err(Fault::Cancelled))
    }
   }else{
    Some(Err(Fault::Cancelled))
   };
   let Some(result)=outcome else{return false;};
   let wait=state.direct_receive.take().unwrap();
   if let Some(timer)=wait.timer{self.env.waits.discard(timer);}
   match result{
    Ok(reply)=>{if let Err(error)=state.core.resume(wait.await_ticket,reply){
     state.core.abort_current(crate::async_actor::fault(&error));
    }},
    Err(fault)=>{state.core.abort_current(fault);},
   }
   return true;
  }
  let Some(slot)=state.wait.as_ref() else{return true;};
  let Some(delivery)=self.env.waits.take_ready(slot.ticket) else{return false;};
  let slot=state.wait.take().unwrap();state.effect=None;state.partial_write=None;
  let result=if delivery.source!=slot.source||delivery.code.version!=slot.image.version||delivery.code.release_id!=slot.image.release_id{
   Err(invalid("await delivery differs from registered code/source"))
  }else{match delivery.event{
   WaitEvent::Timer if matches!(slot.source,WaitSource::Timer(_))=>Ok(None),
   WaitEvent::Rpc(bytes) if matches!(slot.source,WaitSource::Rpc(_))=>match &slot.result{
    Some(shape)=>value_wire::decode(shape,&bytes).map(Some).map_err(|error|invalid(error.0)),
    None if bytes.is_empty()=>Ok(None),None=>Err(invalid("awaiting a void call received a payload")),
   },
   WaitEvent::LocalReply(reply) if matches!(slot.source,WaitSource::Rpc(_))=>reply.into_value(slot.result.as_deref()),
   WaitEvent::Packet4(reply) if matches!(slot.source,WaitSource::Rpc(_))=>Ok(Some(reply.into_value())),
   WaitEvent::Deadline=>Err(Fault::DeadlineExceeded),WaitEvent::Cancelled=>Err(Fault::Cancelled),
   WaitEvent::Failed(fault)=>Err(fault),
   _=>Err(invalid("unexpected await delivery")),
  }};
  match result{
   Ok(reply)=>{if let Err(error)=state.core.resume(slot.await_ticket,reply){
    let fault=match error{crate::owned_async::Error::Cancelled=>Fault::Cancelled,
     crate::owned_async::Error::DeadlineExceeded=>Fault::DeadlineExceeded,
     crate::owned_async::Error::DepthExceeded=>Fault::DepthExceeded,
     crate::owned_async::Error::MemoryExceeded=>Fault::MemoryExceeded,
     crate::owned_async::Error::OutputExceeded=>Fault::OutputExceeded,
     other=>invalid(format!("await resume: {other:?}"))};
    state.core.abort_current(fault);
   }},
   Err(fault)=>{state.core.abort_current(fault);},
  }
  true
 }
 /// Transfer an external intent once. Builtin sleeps are driven internally.
 /// A claimed intent is still subject to begin_submission() immediately
 /// before host I/O. Dropping an unsubmitted intent cancels its wait.
 pub fn take_effect(&self)->Option<Effect>{
  self.claim_effect(&mut lock(&self.state))
 }
 fn claim_effect(&self,state:&mut State)->Option<Effect>{
  let slot=state.wait.as_ref()?;
  let WaitSource::Rpc(id)=slot.source else{return None;};
  if !self.env.waits.claim_rpc_effect(slot.ticket,id){return None;}
  let ticket=slot.ticket;let request=*state.effect.take()?;
  let partial_write=state.partial_write.take().map(|p|*p);
  let options=state.core.current_options()?;
  let deadline=self.env.waits.deadline(ticket);
  Some(Effect{request,partial_write,waits:Arc::clone(&self.env.waits),ticket,id,submitted:false,options,owner:self.this.clone(),scope:state.core.current_lifetime()?,created:Instant::now(),cached_deadline:deadline,operation_deadline:None})
 }
}
struct SmallCalleeKey{
 inline:[u8;64],
 len:u16,
 overflow:Option<Box<str>>,
}
impl SmallCalleeKey{
 const fn empty()->Self{Self{inline:[0;64],len:0,overflow:None}}
 #[inline]
 fn matches(&self,s:&str)->bool{
  if let Some(ov)=&self.overflow{return ov.as_ref()==s;}
  let bytes=s.as_bytes();
  bytes.len()==self.len as usize&&&self.inline[..self.len as usize]==bytes
 }
 #[inline]
 fn set(&mut self,s:&str){
  let bytes=s.as_bytes();
  if bytes.len()<=64{
   self.inline[..bytes.len()].copy_from_slice(bytes);
   self.len=bytes.len() as u16;
   self.overflow=None;
  }else{
   self.len=0;
   self.overflow=Some(s.into());
  }
 }
}
struct InlineOpCache{
 epoch:u64,
 callee:SmallCalleeKey,
 target_type:u128,
 handler:u32,
}
impl InlineOpCache{
 fn empty()->Self{Self{epoch:u64::MAX,callee:SmallCalleeKey::empty(),target_type:0,handler:0}}
 #[inline]
 fn resolve(&mut self,local:&crate::local_actor::Handle,callee:&str)->Result<(u128,u32),Fault>{
  let epoch=local.catalog_epoch();
  if self.epoch==epoch&&self.target_type!=0&&self.callee.matches(callee){
   return Ok((self.target_type,self.handler));
  }
  let resolved=local.resolve_direct_send(callee).ok_or_else(||invalid("unknown direct send operation"))?;
  self.epoch=epoch;
  self.callee.set(callee);
  self.target_type=resolved.0;
  self.handler=resolved.1;
  Ok(resolved)
 }
}
struct InlineSendCache{
 callee:SmallCalleeKey,
 target_type:u128,
 handler:u32,
 slot:u64,
 target:Option<Arc<ScheduledActor>>,
}
impl InlineSendCache{
 fn empty()->Self{
  Self{callee:SmallCalleeKey::empty(),target_type:0,handler:0,slot:u64::MAX,target:None}
 }
}
struct InlineRecvCache{
 callee:SmallCalleeKey,
 target_type:u128,
 handler:u32,
 unwrap:bool,
}
struct InlineRouteCaches{
 cache:InlineSendCache,
 call_cache:InlineSendCache,
 req_cache:InlineSendCache,
 recv_cache:InlineRecvCache,
}
impl InlineRouteCaches{
 fn empty()->Self{
  Self{
   cache:InlineSendCache::empty(),
   call_cache:InlineSendCache::empty(),
   req_cache:InlineSendCache::empty(),
   recv_cache:InlineRecvCache{callee:SmallCalleeKey::empty(),target_type:0,handler:0,unwrap:false},
  }
 }
}
struct InlineSendCtx<'a>{
 actor:&'a ScheduledActor,
 borrowed_owner:Option<&'a Arc<Owner>>,
 owner:std::cell::OnceCell<Option<Arc<Owner>>>,
 local:Option<&'a crate::local_actor::Handle>,
 io:Option<&'a crate::std_io::Handle>,
 uses_wait_any:bool,
 scope:std::cell::RefCell<Option<std::sync::Weak<std::sync::atomic::AtomicBool>>>,
 // Slice-local reply is consumed without a heap allocation. Persist only
 // an unconsumed reply at a suspension/slice boundary in the cold Actor state.
 last_direct_ref:std::cell::RefCell<Option<CompletedDirectRef>>,
 process_dict:std::cell::RefCell<Option<Box<crate::process_dict::Dictionary>>>,
 cached_table:std::cell::RefCell<Option<crate::concurrent::TableSlot>>,
 created_resources:std::cell::Cell<bool>,
 op_cache:std::cell::RefCell<Option<Box<InlineOpCache>>>,
 route_caches:std::cell::RefCell<Option<Box<InlineRouteCaches>>>,
 direct_tcp:std::cell::RefCell<Option<(u64,Arc<cel_net::sockets::DirectTcp>)>>,
 new_direct_sockets:std::cell::RefCell<Vec<u64>>,
 closed_direct_sockets:std::cell::RefCell<Vec<u64>>,
 pending_direct_tcp_read:std::cell::RefCell<Option<DirectTcpReadWait>>,
 pending_inline_call:std::cell::Cell<Option<(cel_mailbox::Reference,u128,u32)>>,
 staged:std::cell::RefCell<StagedDirectBatch>,
 fast_gate:std::cell::RefCell<Option<release::GateTicket<'a>>>,
 allow_handoff:bool,
 handoff_target:std::cell::RefCell<Option<PendingHandoff>>,
}
struct PendingHandoff{
 target:Arc<ScheduledActor>,
 direct_u64:Option<(u32,u64)>,
}
impl PendingHandoff{
 #[inline]
 fn materialize_msg(&mut self){
  if let Some((handler,value))=self.direct_u64.take(){
   if !self.target.closed_atomic.load(Ordering::Acquire)
    && self.target.direct_inbox.push(Ingress::SendU64{handler,value}).is_ok()
   {
    self.target.env.trace.record(self.target.id,"send",Some(handler));
   }
  }
 }
 #[inline]
 fn enqueue_or_drop(self){
  let PendingHandoff{target,direct_u64}=self;
  if let Some((handler,value))=direct_u64{
   if !target.closed_atomic.load(Ordering::Acquire)
    && target.direct_inbox.push(Ingress::SendU64{handler,value}).is_ok()
   {
    target.env.trace.record(target.id,"send",Some(handler));
   }
  }
  if !target.env.scheduler.enqueue(Arc::clone(&target) as Arc<dyn Runnable>){
   target.scheduled_atomic.store(false,Ordering::Release);
  }
 }
}
struct FastLeafSendHost<'a>{
 actor:&'a ScheduledActor,
 owner:&'a Arc<Owner>,
 local:&'a crate::local_actor::Handle,
 op_cache:std::cell::RefCell<&'a mut Option<Box<InlineOpCache>>>,
 allow_handoff:bool,
 handoff:std::cell::RefCell<Option<PendingHandoff>>,
}
impl FastLeafSendHost<'_>{
 #[inline]
 fn materialize_handoff_msg(&self){
  if let Some(pending)=self.handoff.borrow_mut().as_mut(){
   pending.materialize_msg();
  }
 }
}
impl Drop for FastLeafSendHost<'_>{
 fn drop(&mut self){
  if let Some(prev)=self.handoff.borrow_mut().take(){prev.enqueue_or_drop();}
 }
}
impl crate::owned_async::DirectSendHost for FastLeafSendHost<'_>{
 #[inline]
 fn send_inline_scalars(&self,callee:&str,domain:u64,slot:u64,scalars:crate::owned_async::InlineScalars,options:&Options)->Result<bool,Fault>{
  self.materialize_handoff_msg();
  if domain!=self.owner.domain(){return Err(invalid("ActorRef belongs to a different VM"));}
  if !options.same_detached_limits(&self.owner.config.frame){return Ok(false);}
  let (target_type,handler)=self.op_cache.borrow_mut().get_or_insert_with(||Box::new(InlineOpCache::empty())).resolve(self.local,callee)?;
  self.owner.directory.with_slot(slot,|actor|{
   let Some(target)=actor.filter(|actor|actor.actor_type==target_type) else{
    return Err(invalid("stale ActorRef or Actor type mismatch"));
   };
   if self.allow_handoff&&target.id!=self.actor.id&&Arc::ptr_eq(&self.actor.env.gate,&target.env.gate)&&target.mailbox_quota.is_none(){
    if target.closed_atomic.load(Ordering::Acquire){return Err(Fault::Cancelled);}
    if let Some(value)=scalars.single_u64(){
     if let Some(claimed)=target.try_claim_schedule(){
      if let Some(prev)=self.handoff.borrow_mut().replace(PendingHandoff{target:claimed,direct_u64:Some((handler,value))}){
       prev.enqueue_or_drop();
      }
      return Ok(true);
     }
    }
    if target.try_push_direct_scalars_open(handler,scalars)?{
     if let Some(claimed)=target.try_claim_schedule(){
      if let Some(prev)=self.handoff.borrow_mut().replace(PendingHandoff{target:claimed,direct_u64:None}){
       prev.enqueue_or_drop();
      }
     }
     return Ok(true);
    }
    return Ok(false);
   }
   target.try_send_direct_scalars(handler,scalars)
  })
 }
 fn send_inline(&self,callee:&str,domain:u64,slot:u64,arguments:crate::owned_async::DirectArgs,options:&Options)->Result<(),Fault>{
  self.materialize_handoff_msg();
  if domain!=self.owner.domain(){return Err(invalid("ActorRef belongs to a different VM"));}
  let opts=if options.same_detached_limits(&self.owner.config.frame){None}else{let mut copy=options.clone();copy.cancel=None;Some(copy)};
  let (target_type,handler)=self.op_cache.borrow_mut().get_or_insert_with(||Box::new(InlineOpCache::empty())).resolve(self.local,callee)?;
  self.owner.directory.with_slot(slot,|actor|{
   let Some(target)=actor.filter(|actor|actor.actor_type==target_type) else{
    return Err(invalid("stale ActorRef or Actor type mismatch"));
   };
   target.try_send_direct(handler,arguments,opts)
  })
 }
}
const STAGED_BUCKETS_SHIFT:u32=7;
const STAGED_BUCKETS:usize=1<<STAGED_BUCKETS_SHIFT;
const STAGED_BUCKETS_MASK:usize=STAGED_BUCKETS-1;
const STAGED_BUCKET_CAP:usize=32;
#[inline]
fn staged_bucket_idx(id:u64)->usize{
 ((id.wrapping_mul(0x9e37_79b9_7f4a_7c15))>>(64-STAGED_BUCKETS_SHIFT)) as usize
}
struct StagedBucket{
 actor_id:u64,
 target:Option<Arc<ScheduledActor>>,
 items:Vec<Ingress>,
}
struct StagedDirectBatch{
 buckets:Vec<StagedBucket>,
 total:usize,
 pushes:u32,
 evictions:u32,
 bypass:bool,
}
impl StagedDirectBatch{
 fn new()->Self{Self{buckets:Vec::new(),total:0,pushes:0,evictions:0,bypass:false}}
 #[inline]
 fn is_empty(&self)->bool{self.total==0}
}
impl Drop for InlineSendCtx<'_>{
 fn drop(&mut self){let _=self.flush_staged();self.flush_handoff();self.fast_gate.borrow_mut().take();}
}
static EMPTY_SCOPE:std::sync::Weak<std::sync::atomic::AtomicBool>=std::sync::Weak::new();
impl<'a> InlineSendCtx<'a>{
 fn new(actor:&'a ScheduledActor,uses_wait_any:bool,scope:Option<std::sync::Weak<std::sync::atomic::AtomicBool>>,last_direct_ref:Option<Box<CompletedDirectRef>>,process_dict:Option<Box<crate::process_dict::Dictionary>>,cached_table:Option<crate::concurrent::TableSlot>,cached_direct_tcp:Option<(u64,Arc<cel_net::sockets::DirectTcp>)>,op_cache:Option<Box<InlineOpCache>>)->Self{
  Self{
   actor,
   borrowed_owner:None,
   owner:std::cell::OnceCell::new(),
   local:actor.env.local.get(),
   io:actor.env.io.as_ref(),
   uses_wait_any,
   scope:std::cell::RefCell::new(scope),
   last_direct_ref:std::cell::RefCell::new(last_direct_ref.map(|value| *value)),
   process_dict:std::cell::RefCell::new(process_dict),
   cached_table:std::cell::RefCell::new(cached_table),
   created_resources:std::cell::Cell::new(false),
   op_cache:std::cell::RefCell::new(op_cache),
   route_caches:std::cell::RefCell::new(None),
   direct_tcp:std::cell::RefCell::new(cached_direct_tcp),
   new_direct_sockets:std::cell::RefCell::new(Vec::new()),
   closed_direct_sockets:std::cell::RefCell::new(Vec::new()),
   pending_direct_tcp_read:std::cell::RefCell::new(None),
   pending_inline_call:std::cell::Cell::new(None),
   staged:std::cell::RefCell::new(StagedDirectBatch::new()),
   fast_gate:std::cell::RefCell::new(None),
   allow_handoff:false,
   handoff_target:std::cell::RefCell::new(None),
  }
 }
 #[inline]
 fn with_handoff(mut self,allow:bool,owner:Option<&'a Arc<Owner>>)->Self{self.allow_handoff=allow;self.borrowed_owner=owner;self}
 #[inline]
 fn with_staged(self,staged:Option<Box<StagedDirectBatch>>)->Self{
  if let Some(batch)=staged{
   *self.staged.borrow_mut() = *batch;
  }
  self
 }
 #[inline]
 #[allow(dead_code)]
 fn take_staged_nonempty(&self)->Option<Box<StagedDirectBatch>>{
  let mut staged=self.staged.borrow_mut();
  if staged.is_empty(){
   None
  }else{
   Some(Box::new(std::mem::replace(&mut *staged,StagedDirectBatch::new())))
  }
 }
 #[inline]
 fn materialize_handoff_msg(&self){
  if let Some(pending)=self.handoff_target.borrow_mut().as_mut(){
   pending.materialize_msg();
  }
 }
 #[inline]
 fn record_handoff(&self,target:Arc<ScheduledActor>,direct_u64:Option<(u32,u64)>){
  let mut slot=self.handoff_target.borrow_mut();
  if let Some(prev)=slot.replace(PendingHandoff{target,direct_u64}){
   prev.enqueue_or_drop();
  }
 }
 #[inline]
 fn flush_handoff(&self){
  if let Some(prev)=self.handoff_target.borrow_mut().take(){
   prev.enqueue_or_drop();
  }
 }
 #[inline]
 fn take_handoff(&self)->Option<PendingHandoff>{self.handoff_target.borrow_mut().take()}
 #[inline]
 fn owner(&self)->Option<&Arc<Owner>>{
  if let Some(owner)=self.borrowed_owner{return Some(owner);}
  self.owner.get_or_init(||self.actor.owner.upgrade()).as_ref()
 }
 fn lookup_direct_tcp(&self,handle:u64)->Option<Arc<cel_net::sockets::DirectTcp>>{
  if let Some((cached,direct))=self.direct_tcp.borrow().as_ref(){
   if *cached==handle{return Some(Arc::clone(direct));}
  }
  let direct=self.io?.lookup_direct_tcp(handle)?;
  *self.direct_tcp.borrow_mut()=Some((handle,Arc::clone(&direct)));
  Some(direct)
 }
 fn take_last_ref(&self)->Option<Box<CompletedDirectRef>>{self.last_direct_ref.borrow_mut().take().map(Box::new)}
 fn put_last_ref(&self,val:Option<Box<CompletedDirectRef>>){*self.last_direct_ref.borrow_mut()=val.map(|value| *value);}
 fn take_process_dict(&self)->Option<Box<crate::process_dict::Dictionary>>{self.process_dict.borrow_mut().take()}
 fn put_process_dict(&self,val:Option<Box<crate::process_dict::Dictionary>>){*self.process_dict.borrow_mut()=val;}
 fn take_cached_table(&self)->Option<crate::concurrent::TableSlot>{self.cached_table.borrow_mut().take()}
 fn take_direct_tcp(&self)->Option<(u64,Arc<cel_net::sockets::DirectTcp>)>{self.direct_tcp.borrow_mut().take()}
 fn drain_new_direct_sockets(&self,state:&mut State){for h in self.closed_direct_sockets.borrow_mut().drain(..){ScheduledActor::remove_owned_direct_socket_in(state,h);}for h in self.new_direct_sockets.borrow_mut().drain(..){ScheduledActor::push_owned_direct_socket_in(state,h);}}
 #[inline]
 fn take_op_cache(&self)->Option<Box<InlineOpCache>>{
  self.op_cache.borrow_mut().take()
 }
 fn request_inline_payload(&self,callee:&str,receiver:&Value,payload:LocalRequestPayload<'_>,options:&Options)->Result<crate::owned_async::InlineOpOutcome,Fault>{
  self.materialize_handoff_msg();
  self.flush_staged()?;
  use crate::owned_async::InlineOpOutcome;
  let Some(local)=self.local else{return Ok(InlineOpOutcome::Suspend);};
  let Some(owner)=self.owner() else{return Err(Fault::Cancelled);};
  if owner.config.service.is_some()||self.uses_wait_any||options.shared.as_ref().is_some_and(|b|b.is_scoped_work()){
   return Ok(InlineOpOutcome::Suspend);
  }
  let Value::Record(receiver)=receiver else{return Err(invalid("request needs ActorRef"));};
  let [Value::U64(domain),Value::U64(slot)]=receiver.as_slice() else{return Err(invalid("invalid request ActorRef"));};
  let (domain,slot)=(*domain,*slot);
  if domain!=owner.domain(){return Err(invalid("ActorRef belongs to a different VM"));}
  if slot==self.actor.id{return Ok(InlineOpOutcome::Suspend);}
  let (target_type,handler,target)={
   let mut rc=self.route_caches.borrow_mut();
   let cache=&mut rc.get_or_insert_with(||Box::new(InlineRouteCaches::empty())).req_cache;
   if cache.target_type!=0&&cache.callee.matches(callee)&&cache.slot==slot{
    if let Some(target)=cache.target.take(){
     if !target.closed_atomic.load(Ordering::Acquire){
      (cache.target_type,cache.handler,target)
     }else{
      let Some(target)=owner.directory.get(slot).filter(|a|a.actor_type==cache.target_type) else{
       return Err(invalid("stale ActorRef or Actor type mismatch"));
      };
      (cache.target_type,cache.handler,target)
     }
    }else{
     let Some(target)=owner.directory.get(slot).filter(|a|a.actor_type==cache.target_type) else{
      return Err(invalid("stale ActorRef or Actor type mismatch"));
     };
     (cache.target_type,cache.handler,target)
    }
   }else{
    let (tt,h)=if cache.target_type!=0&&cache.callee.matches(callee){
     (cache.target_type,cache.handler)
    }else{
     let Some(resolved)=local.resolve_direct_request(callee) else{return Ok(InlineOpOutcome::Suspend);};
     cache.callee.set(callee);cache.target_type=resolved.0;cache.handler=resolved.1;
     resolved
    };
    let Some(target)=owner.directory.get(slot).filter(|a|a.actor_type==tt) else{
     return Err(invalid("stale ActorRef or Actor type mismatch"));
    };
    cache.slot=slot;
    (tt,h,target)
   }
  };
  let reference=match cel_mailbox::Reference::fresh(){
   Ok(r)=>r,
   Err(e)=>{
    if let Some(rc)=self.route_caches.borrow_mut().as_mut(){rc.req_cache.target=Some(target);}
    return Err(invalid(format!("request Ref: {e:?}")));
   }
  };
  let mut inserted_ref=false;
  let outcome=target.try_admit_or_run_local_request(handler,payload,options,||{
   let refs=self.actor.direct_refs_box();
   let cancel=Arc::new(AtomicBool::new(false));
   lock(&refs).entries.insert(reference,DirectRefEntry{actor_type:target_type,handler,result:None,reply_bytes:0,waiting:false,cancel:Arc::clone(&cancel),target:Arc::downgrade(&target)});
   inserted_ref=true;
   let mut call_opts=options.clone();
   call_opts.cancel=Some(cancel);
   let caller_weak=self.actor.this.clone();
   let refs_cb=Arc::clone(&refs);
   let cb:Box<dyn FnOnce(Result<Option<Value>,Fault>)+Send>=Box::new(move |res|{
    let inline_bytes=caller_weak.upgrade().map_or(0,|c|c.last_direct_ref_bytes.load(Ordering::Acquire));
    let wake=lock(&refs_cb).store_reply(&reference,res,Instant::now(),inline_bytes);
    if wake{
     if let Some(caller)=caller_weak.upgrade(){caller.schedule_atomic();}
    }
   });
   (call_opts,cb)
  });
  if let Some(rc)=self.route_caches.borrow_mut().as_mut(){rc.req_cache.target=Some(target);}
  match outcome{
   Ok(LocalRequestResult::Completed(res))=>{
    let mut slot_ref=self.last_direct_ref.borrow_mut();
    if let Some(old)=slot_ref.take(){
     let refs=self.actor.direct_refs_box();
     let mut guard=lock(&refs);
     guard.insert_completed(old);
    }
    let reply_bytes=direct_reply_bytes(&res);
    if self.actor.direct_refs.get().is_some(){
     self.actor.last_direct_ref_bytes.store(reply_bytes,Ordering::Release);
    }
    *slot_ref=Some(CompletedDirectRef{
     reference,actor_type:target_type,handler,result:res,reply_bytes,arrived:None,
    });
    let [ra,rb,rc]=reference.parts();
    let ref_val=Value::Record(vec![Value::U64(ra),Value::U64(rb),Value::U64(rc)]);
    Ok(InlineOpOutcome::Done(Some(ref_val)))
   }
   Ok(LocalRequestResult::Queued)=>{
    let ref_val=Value::Record(reference.parts().into_iter().map(Value::U64).collect());
    Ok(InlineOpOutcome::Done(Some(ref_val)))
   }
   Ok(LocalRequestResult::BusyFallback)=>{
    if inserted_ref{if let Some(refs)=self.actor.direct_refs.get(){lock(refs).remove_entry(&reference);}}
    Ok(InlineOpOutcome::Suspend)
   }
   Err(fault)=>{
    if inserted_ref{if let Some(refs)=self.actor.direct_refs.get(){lock(refs).remove_entry(&reference);}}
    Err(fault)
   }
  }
 }
 #[inline]
 fn ensure_fast_gate(&self)->bool{
  if self.actor.env.gate.is_active(){
   self.fast_gate.borrow_mut().take();
   return false;
  }
  if self.fast_gate.borrow().is_some(){
   return true;
  }
  if let Some(ticket)=self.actor.env.gate.try_fast_ticket(){
   *self.fast_gate.borrow_mut()=Some(ticket);
   true
  }else{
   false
  }
 }
 fn flush_bucket_items(target:&ScheduledActor,items:&mut Vec<Ingress>,has_fast_gate:bool)->Result<(),Fault>{
  if items.is_empty(){return Ok(());}
  let _temp_gate=if has_fast_gate{None}else{Some(target.env.gate.admit(true)?)};
  let trace_on=target.env.trace.is_enabled();
  if trace_on{
   for item in items.iter(){
    let h=match item{
     Ingress::SendScalars{handler,..}|Ingress::SendFlat{handler,..}|Ingress::SendU64{handler,..}=>Some(*handler),
     _=>None,
    };
    target.env.trace.record(target.id,"send",h);
   }
  }
  let res=target.direct_inbox.push_unbounded_chain(items.drain(..));
  match res{
   Ok(_)=>{
    target.schedule_inbox();
    Ok(())
   }
   Err(_)=>Err(Fault::Cancelled),
  }
 }
 fn flush_staged_inner(staged:&mut StagedDirectBatch,has_fast:bool)->Result<(),Fault>{
  if staged.total==0{return Ok(());}
  staged.total=0;
  let mut first_err:Option<Fault>=None;
  for bucket in &mut staged.buckets{
   if bucket.items.is_empty(){continue;}
   if let Some(target)=bucket.target.take(){
    bucket.actor_id=0;
    if let Err(err)=Self::flush_bucket_items(&target,&mut bucket.items,has_fast){
     if first_err.is_none(){first_err=Some(err);}
    }
   }else{
    bucket.items.clear();
   }
  }
  if let Some(err)=first_err{Err(err)}else{Ok(())}
 }
 fn flush_staged(&self)->Result<(),Fault>{
  let mut staged=self.staged.borrow_mut();
  staged.pushes=0;
  staged.evictions=0;
  staged.bypass=false;
  if staged.total==0{return Ok(());}
  drop(staged);
  let has_fast=self.ensure_fast_gate();
  let mut staged=self.staged.borrow_mut();
  Self::flush_staged_inner(&mut staged,has_fast)
 }
 #[inline]
 fn push_direct_bypass(target:&ScheduledActor,ingress:Ingress,has_fast:bool)->Result<(),Fault>{
  let _temp_gate=if has_fast{None}else{Some(target.env.gate.admit(true)?)};
  if target.env.trace.is_enabled(){
   let h=match &ingress{
    Ingress::SendScalars{handler,..}|Ingress::SendFlat{handler,..}|Ingress::SendU64{handler,..}=>Some(*handler),
    _=>None,
   };
   target.env.trace.record(target.id,"send",h);
  }
  match target.direct_inbox.push(ingress){
   Ok(())=>{target.schedule_inbox();Ok(())}
   Err(_)=>Err(Fault::Cancelled),
  }
 }
 #[inline]
 fn stage_direct(&self,target:&ScheduledActor,ingress:Ingress)->Result<(),Fault>{
  let has_fast=self.ensure_fast_gate();
  let mut staged=self.staged.borrow_mut();
  if staged.bypass{
   drop(staged);
   return Self::push_direct_bypass(target,ingress,has_fast);
  }
  if staged.buckets.is_empty(){
   staged.buckets=(0..STAGED_BUCKETS).map(|_|StagedBucket{actor_id:0,target:None,items:Vec::new()}).collect();
  }
  let idx0=staged_bucket_idx(target.id);
  let idx1=(idx0+1)&STAGED_BUCKETS_MASK;
  let idx={
   let b=&staged.buckets;
   if b[idx0].actor_id==target.id{
    idx0
   }else if b[idx1].actor_id==target.id{
    idx1
   }else if b[idx0].actor_id==0{
    idx0
   }else if b[idx1].actor_id==0{
    idx1
   }else{
    idx0
   }
  };
  staged.pushes=staged.pushes.saturating_add(1);
  let mut evicted=false;
  {
   let s=&mut *staged;
   let bucket=&mut s.buckets[idx];
   if bucket.actor_id!=0&&bucket.actor_id!=target.id{
    evicted=true;
    let count=bucket.items.len();
    s.total=s.total.saturating_sub(count);
    bucket.actor_id=0;
    if let Some(old_target)=bucket.target.take(){
     Self::flush_bucket_items(&old_target,&mut bucket.items,has_fast)?;
    }else{
     bucket.items.clear();
    }
   }
  }
  if evicted{
   staged.evictions=staged.evictions.saturating_add(1);
   if staged.evictions>=8&&staged.evictions.saturating_mul(2)>=staged.pushes{
    Self::flush_staged_inner(&mut staged,has_fast)?;
    staged.bypass=true;
    drop(staged);
    return Self::push_direct_bypass(target,ingress,has_fast);
   }
  }
  let s=&mut *staged;
  let bucket=&mut s.buckets[idx];
  if bucket.target.is_none(){
   let Some(target_arc)=target.this.upgrade() else{return Err(Fault::Cancelled);};
   bucket.actor_id=target.id;
   bucket.target=Some(target_arc);
   if bucket.items.capacity()<STAGED_BUCKET_CAP{
    bucket.items.reserve(STAGED_BUCKET_CAP);
   }
  }
  bucket.items.push(ingress);
  s.total+=1;
  if bucket.items.len()>=STAGED_BUCKET_CAP{
   let count=bucket.items.len();
   s.total=s.total.saturating_sub(count);
   bucket.actor_id=0;
   if let Some(ft)=bucket.target.take(){
    Self::flush_bucket_items(&ft,&mut bucket.items,has_fast)?;
   }else{
    bucket.items.clear();
   }
  }
  Ok(())
 }
}
impl crate::owned_async::DirectSendHost for InlineSendCtx<'_>{
 fn code_apply_prepare(&self,args:&[&Value],result:Option<&celc_mir::sum_layout::ValueShape>)->crate::scheduled_actor::code::DynamicApplyPlan{
  self.actor.env.code.prepare_dynamic_call(args,result)
 }
 fn table_point(&self,name:&str,args:&mut [Value],result:Option<&celc_mir::sum_layout::ValueShape>)->Result<Option<Value>,Fault>{
  self.materialize_handoff_msg();
  self.flush_staged()?;
  let Some(point)=celc_async_mir::owned::table_point(name) else{return Ok(None)};
  if point.module=="process_clock"{
   if result!=Some(&celc_mir::sum_layout::ValueShape::U64){return Err(invalid("process clock reply signature mismatch"));}
   let elapsed=self.actor.env.process.uptime();
   let value=match point.operation{
    "monotonic_ns"=>elapsed.as_nanos().min(u128::from(u64::MAX)) as u64,
    "monotonic_us"=>elapsed.as_micros().min(u128::from(u64::MAX)) as u64,
    "monotonic_ms"=>elapsed.as_millis().min(u128::from(u64::MAX)) as u64,
    _=>return Ok(None),
   };
   return Ok(Some(Value::U64(value)));
  }
  if !crate::concurrent::accepts(point.output,result){return Err(invalid("shared resource effect reply signature mismatch"));}
  // Point operations cannot create resources or register a mutex waiter. Registry
  // lookup, ownership/access checks and quota enforcement are shared with register().
  let outcome=if point.module=="process_dict"{
   crate::process_dict::execute(&mut self.process_dict.borrow_mut(),point.operation,args)
  }else{
   let scope_guard=self.scope.borrow();
   if point.module=="mutex"&&scope_guard.is_none(){return Ok(None);}
   let scope=scope_guard.as_ref().unwrap_or(&EMPTY_SCOPE);
   let mut created=false;
   let expected_shape = result.or_else(|| matches!(point.output, "Option<Term>" | "Vec<Term>" | "Option<{u64, Term}>" | "{Vec<Term>, Option<u64>}").then(crate::concurrent::ets_bridge::default_term_shape));
   #[cfg(feature="actor-profile")]
   let out=crate::perf::request::table(false,||self.actor.env.concurrent.table_point(self.actor.id,scope,point,args,&mut created,expected_shape));
   #[cfg(not(feature="actor-profile"))]
   let out=self.actor.env.concurrent.table_point(self.actor.id,scope,point,args,&mut created,expected_shape);
   if created{self.created_resources.set(true);}
   out
  };
  let result=match outcome{
   Ok(v)=>Value::Ok(Box::new(v)),
   Err(e)=>Value::Err(Box::new(Value::Text(e))),
  };
  Ok(Some(result))
 }
 fn monotonic_raw(&self,op:&str)->Option<u64>{
  let elapsed=self.actor.env.process.uptime();
  Some(match op{
   "monotonic_ns"=>elapsed.as_nanos().min(u128::from(u64::MAX)) as u64,
   "monotonic_us"=>elapsed.as_micros().min(u128::from(u64::MAX)) as u64,
   "monotonic_ms"=>elapsed.as_millis().min(u128::from(u64::MAX)) as u64,
   _=>return None,
  })
 }
 fn pdict_get_raw(&self,key:&[u8])->Option<Result<Option<cel_table::SmallBytes>,String>>{
  Some(crate::process_dict::get_raw(&self.process_dict.borrow(),key))
 }
 fn pdict_put_raw(&self,key:&[u8],val:&[u8])->Option<Result<Option<cel_table::SmallBytes>,String>>{
  Some(crate::process_dict::put_raw(&mut self.process_dict.borrow_mut(),key,val))
 }
 fn pdict_erase_raw(&self,key:&[u8])->Option<Result<Option<cel_table::SmallBytes>,String>>{
  Some(crate::process_dict::erase_raw(&mut self.process_dict.borrow_mut(),key))
 }
 fn pdict_entries_raw(&self)->Option<Result<Vec<(cel_table::SmallBytes,cel_table::SmallBytes)>,String>>{
  Some(Ok(crate::process_dict::entries_raw(&self.process_dict.borrow())))
 }
 fn pdict_size_raw(&self)->Option<Result<u64,String>>{
  Some(Ok(crate::process_dict::size_raw(&self.process_dict.borrow())))
 }
 fn table_get_raw(&self,ordered:bool,id:u64,key:&[u8])->Option<Result<Option<cel_table::SmallBytes>,String>>{
  Some(self.actor.env.concurrent.table_get_raw(self.actor.id,ordered,id,key))
 }
 fn table_put_raw(&self,ordered:bool,id:u64,key:&[u8],val:&[u8],if_absent:bool)->Option<Result<bool,String>>{
  self.materialize_handoff_msg();
  let _=self.flush_staged();
  Some(self.actor.env.concurrent.table_put_raw(self.actor.id,ordered,id,key,val,if_absent))
 }
 fn table_remove_raw(&self,ordered:bool,id:u64,key:&[u8])->Option<Result<bool,String>>{
  self.materialize_handoff_msg();
  let _=self.flush_staged();
  Some(self.actor.env.concurrent.table_remove_raw(self.actor.id,ordered,id,key))
 }
 fn table_len_raw(&self,ordered:bool,id:u64)->Option<Result<u64,String>>{
  Some(self.actor.env.concurrent.table_len_raw(self.actor.id,ordered,id))
 }
 fn table_scan_raw(&self,id:u64,cursor:u64,limit:u64)->Option<Result<(u64,Vec<(cel_table::SmallBytes,cel_table::SmallBytes)>),String>>{
  Some(self.actor.env.concurrent.table_scan_raw(self.actor.id,id,cursor,limit))
 }
 fn ordered_table_first_raw(&self,id:u64)->Option<Result<Option<(cel_table::SmallBytes,cel_table::SmallBytes)>,String>>{
  Some(self.actor.env.concurrent.ordered_table_first_raw(self.actor.id,id))
 }
 fn ordered_table_last_raw(&self,id:u64)->Option<Result<Option<(cel_table::SmallBytes,cel_table::SmallBytes)>,String>>{
  Some(self.actor.env.concurrent.ordered_table_last_raw(self.actor.id,id))
 }
 fn ordered_table_prev_raw(&self,id:u64,key:&[u8])->Option<Result<Option<(cel_table::SmallBytes,cel_table::SmallBytes)>,String>>{
  Some(self.actor.env.concurrent.ordered_table_prev_raw(self.actor.id,id,key))
 }
 fn ordered_table_next_raw(&self,id:u64,key:&[u8])->Option<Result<Option<(cel_table::SmallBytes,cel_table::SmallBytes)>,String>>{
  Some(self.actor.env.concurrent.ordered_table_next_raw(self.actor.id,id,key))
 }
 fn ordered_table_range_raw(&self,id:u64,start:&[u8],end:&[u8],limit:u64)->Option<Result<Vec<(cel_table::SmallBytes,cel_table::SmallBytes)>,String>>{
  Some(self.actor.env.concurrent.ordered_table_range_raw(self.actor.id,id,start,end,limit))
 }
 fn atomic_registry(&self)->Option<&crate::concurrent::Registry>{
  Some(&self.actor.env.concurrent)
 }
 fn pdict_cell(&self)->Option<&std::cell::RefCell<Option<Box<crate::process_dict::Dictionary>>>>{
  Some(&self.process_dict)
 }
 fn table_slot_cell(&self)->Option<&std::cell::RefCell<Option<crate::concurrent::TableSlot>>>{
  Some(&self.cached_table)
 }
 fn table_registry_owner(&self)->Option<(u64,&crate::concurrent::Registry)>{
  Some((self.actor.id,&self.actor.env.concurrent))
 }
 fn set_turn_scope(&self,scope:Option<std::sync::Weak<std::sync::atomic::AtomicBool>>){*self.scope.borrow_mut()=scope;}
 fn mutex_scope(&self)->Option<std::sync::Weak<std::sync::atomic::AtomicBool>>{self.scope.borrow().clone()}
 // Hold one resolved local route only for this bounded, nonblocking
 // source slice. Every element still checks closure, quota and admission.
 fn bind_scalar_send(&self,callee:&str,domain:u64,slot:u64,options:&Options)->Result<Option<crate::owned_async::BoundScalarSend<'_>>,Fault>{
  self.materialize_handoff_msg();
  self.flush_staged()?;
  let Some(local)=self.local else{return Err(invalid("local Actor driver is not attached"));};
  let Some(owner)=self.owner() else{return Err(Fault::Cancelled);};
  if domain!=owner.domain(){return Err(invalid("ActorRef belongs to a different VM"));}
  if owner.config.service.is_some()||!options.same_detached_limits(&owner.config.frame){return Ok(None);}
  let (handler,target)={
   let mut rc=self.route_caches.borrow_mut();
   let cache=&mut rc.get_or_insert_with(||Box::new(InlineRouteCaches::empty())).cache;
   if cache.target_type!=0&&cache.callee.matches(callee)&&cache.slot==slot{
    if let Some(target)=cache.target.as_ref(){
     if !target.closed_atomic.load(Ordering::Acquire){
      (cache.handler,Arc::clone(target))
     }else{
      let (actor_type,handler)=(cache.target_type,cache.handler);
      let Some(target)=owner.directory.get(slot).filter(|actor|actor.actor_type==actor_type) else{
       return Err(invalid("stale ActorRef or Actor type mismatch"));
      };
      cache.target=Some(Arc::clone(&target));
      (handler,target)
     }
    }else{
     let (actor_type,handler)=(cache.target_type,cache.handler);
     let Some(target)=owner.directory.get(slot).filter(|actor|actor.actor_type==actor_type) else{
      return Err(invalid("stale ActorRef or Actor type mismatch"));
     };
     cache.target=Some(Arc::clone(&target));
     (handler,target)
    }
   }else{
    let (actor_type,handler)=if cache.target_type!=0&&cache.callee.matches(callee){
     (cache.target_type,cache.handler)
    }else{
     let resolved=local.resolve_direct_send(callee).ok_or_else(||invalid("unknown direct send operation"))?;
     cache.callee.set(callee);cache.target_type=resolved.0;cache.handler=resolved.1;
     resolved
    };
    let Some(target)=owner.directory.get(slot).filter(|actor|actor.actor_type==actor_type) else{
     return Err(invalid("stale ActorRef or Actor type mismatch"));
    };
    cache.slot=slot;
    cache.target=Some(Arc::clone(&target));
    (handler,target)
   }
  };
  if !Arc::ptr_eq(&self.actor.env.gate,&target.env.gate){return Ok(None);}
  // Never keep a release ticket over a yield. An active upgrade uses the
  // ordinary continuation admission path instead.
  let Some(ticket)=self.actor.env.gate.try_fast_ticket() else{return Ok(None);};
  let chain=target.mailbox_quota.is_none();
  Ok(Some(Box::new(BoundSend{target,ticket,handler,pending:0,value:0,first:true,chain,congested:false})))
 }
 fn send_inline_scalars(&self,callee:&str,domain:u64,slot:u64,scalars:crate::owned_async::InlineScalars,options:&Options)->Result<bool,Fault>{
  self.materialize_handoff_msg();
  let Some(local)=self.local else{return Err(invalid("local Actor driver is not attached"));};
  let Some(owner)=self.owner() else{return Err(Fault::Cancelled);};
  if domain!=owner.domain(){return Err(invalid("ActorRef belongs to a different VM"));}
  if owner.config.service.is_some()||!options.same_detached_limits(&owner.config.frame){
   return Ok(false);
  }
  let (target_type,handler)=self.op_cache.borrow_mut().get_or_insert_with(||Box::new(InlineOpCache::empty())).resolve(local,callee)?;
  // Fast bucket hit: avoids ArcSwap directory lookup, Arc::clone, and Gate SeqCst atomic on multi-send turns.
  {
   let mut staged=self.staged.borrow_mut();
   if !staged.bypass&&!staged.buckets.is_empty(){
    let idx0=staged_bucket_idx(slot);
    let idx1=(idx0+1)&STAGED_BUCKETS_MASK;
    let idx=if staged.buckets[idx0].actor_id==slot{idx0}else{idx1};
    let hit=staged.buckets[idx].actor_id==slot
     &&staged.buckets[idx].target.as_ref().is_some_and(|cur|
      cur.actor_type==target_type&&!cur.closed_atomic.load(Ordering::Acquire)&&cur.mailbox_quota.is_none()&&!cur.env.gate.is_active()
     );
    if hit{
     let ingress=if let Some(value)=scalars.single_u64(){
      Ingress::SendU64{handler,value}
     }else{
      Ingress::SendScalars{handler,meta:scalars.meta,values:scalars.values}
     };
     staged.pushes=staged.pushes.saturating_add(1);
     staged.buckets[idx].items.push(ingress);
     staged.total+=1;
     if staged.buckets[idx].items.len()>=STAGED_BUCKET_CAP{
      let count=staged.buckets[idx].items.len();
      staged.total=staged.total.saturating_sub(count);
      staged.buckets[idx].actor_id=0;
      let has_fast=self.ensure_fast_gate();
      if let Some(ft)=staged.buckets[idx].target.take(){
       Self::flush_bucket_items(&ft,&mut staged.buckets[idx].items,has_fast)?;
      }else{
       staged.buckets[idx].items.clear();
      }
     }
     return Ok(true);
    }
   }
  }
  owner.directory.with_slot(slot,|actor|{
   let Some(target)=actor.filter(|actor|actor.actor_type==target_type) else{
    return Err(invalid("stale ActorRef or Actor type mismatch"));
   };
   let same_gate=Arc::ptr_eq(&self.actor.env.gate,&target.env.gate);
   if same_gate&&target.mailbox_quota.is_none()&&!target.closed_atomic.load(Ordering::Acquire){
    // Preserve zero-inbox tail handoff when this is the first send of the turn to an idle peer.
    if self.allow_handoff&&target.id!=self.actor.id&&self.staged.borrow().is_empty()&&self.handoff_target.borrow().is_none(){
     if let Some(value)=scalars.single_u64(){
      let has_fast=self.ensure_fast_gate();
      let _temp=if has_fast{None}else{Some(target.env.gate.admit(true)?)};
      if let Some(claimed)=target.try_claim_schedule(){
       self.record_handoff(claimed,Some((handler,value)));
       return Ok(true);
      }
     }
    }
    // Otherwise batch into the 32-bucket multi-target staging table (amortizes MPSC head CAS & Gate).
    let ingress=if let Some(value)=scalars.single_u64(){
     Ingress::SendU64{handler,value}
    }else{
     Ingress::SendScalars{handler,meta:scalars.meta,values:scalars.values}
    };
    self.stage_direct(target,ingress)?;
    return Ok(true);
   }
   target.try_send_direct_scalars(handler,scalars)
  })
 }
 fn send_inline_flat(&self,callee:&str,domain:u64,slot:u64,payload:Box<crate::cranelift_jit::flat_msg::FlatJitPayload>,options:&Options)->Result<Option<Box<crate::cranelift_jit::flat_msg::FlatJitPayload>>,Fault>{
  self.materialize_handoff_msg();
  let Some(local)=self.local else{return Err(invalid("local Actor driver is not attached"));};
  let Some(owner)=self.owner() else{return Err(Fault::Cancelled);};
  if domain!=owner.domain(){return Err(invalid("ActorRef belongs to a different VM"));}
  if owner.config.service.is_some()||!options.same_detached_limits(&owner.config.frame){
   return Ok(Some(payload));
  }
  let (target_type,handler)=self.op_cache.borrow_mut().get_or_insert_with(||Box::new(InlineOpCache::empty())).resolve(local,callee)?;
  {
   let mut staged=self.staged.borrow_mut();
   if !staged.bypass&&!staged.buckets.is_empty(){
    let idx=staged_bucket_idx(slot);
    let hit=staged.buckets[idx].actor_id==slot
     &&staged.buckets[idx].target.as_ref().is_some_and(|cur|
      cur.actor_type==target_type&&!cur.closed_atomic.load(Ordering::Acquire)&&cur.mailbox_quota.is_none()&&!cur.env.gate.is_active()
     );
    if hit{
     staged.pushes=staged.pushes.saturating_add(1);
     staged.buckets[idx].items.push(Ingress::SendFlat{handler,payload});
     staged.total+=1;
     if staged.buckets[idx].items.len()>=STAGED_BUCKET_CAP{
      let count=staged.buckets[idx].items.len();
      staged.total=staged.total.saturating_sub(count);
      staged.buckets[idx].actor_id=0;
      let has_fast=self.ensure_fast_gate();
      if let Some(ft)=staged.buckets[idx].target.take(){
       Self::flush_bucket_items(&ft,&mut staged.buckets[idx].items,has_fast)?;
      }else{
       staged.buckets[idx].items.clear();
      }
     }
     return Ok(None);
    }
   }
  }
  owner.directory.with_slot(slot,|actor|{
   let Some(target)=actor.filter(|actor|actor.actor_type==target_type) else{
    return Err(invalid("stale ActorRef or Actor type mismatch"));
   };
   if Arc::ptr_eq(&self.actor.env.gate,&target.env.gate)&&target.mailbox_quota.is_none()&&!target.closed_atomic.load(Ordering::Acquire){
    self.stage_direct(target,Ingress::SendFlat{handler,payload})?;
    return Ok(None);
   }
   target.try_send_direct_flat(handler,payload)
  })
 }
 fn take_recycled_flat(&self,domain:u64,slot:u64)->Option<Box<crate::cranelift_jit::flat_msg::FlatJitPayload>>{
  let owner=self.owner()?;
  if domain!=owner.domain(){return None;}
  owner.directory.with_slot(slot,|actor|actor?.flat_recycle.take_into_pool())
 }
 fn send_inline(&self,callee:&str,domain:u64,slot:u64,arguments:crate::owned_async::DirectArgs,options:&Options)->Result<(),Fault>{
  self.materialize_handoff_msg();
  self.flush_staged()?;
  let Some(local)=self.local else{return Err(invalid("local Actor driver is not attached"));};
  let Some(owner)=self.owner() else{return Err(Fault::Cancelled);};
  if domain!=owner.domain(){return Err(invalid("ActorRef belongs to a different VM"));}
  let opts=if options.same_detached_limits(&owner.config.frame)&&owner.config.service.is_none(){
   None
  }else{
   let mut copy=options.clone();
   copy.cancel=None;
   Some(copy)
  };
  let (target_type,handler)=self.op_cache.borrow_mut().get_or_insert_with(||Box::new(InlineOpCache::empty())).resolve(local,callee)?;
  owner.directory.with_slot(slot,|actor|{
   let Some(target)=actor.filter(|actor|actor.actor_type==target_type) else{
    return Err(invalid("stale ActorRef or Actor type mismatch"));
   };
   if self.allow_handoff&&target.id!=self.actor.id&&Arc::ptr_eq(&self.actor.env.gate,&target.env.gate){
    if target.closed_atomic.load(Ordering::Acquire){return Err(Fault::Cancelled);}
    let _gate=target.env.gate.admit(true)?;
    target.publish_admitted_unchecked(handler,arguments,opts)?;
    if let Some(claimed)=target.try_claim_schedule(){
     self.record_handoff(claimed,None);
    }
    Ok(())
   }else{
    target.try_send_direct(handler,arguments,opts)
   }
  })
 }
 fn request_inline(&self,callee:&str,receiver:&Value,args:&mut crate::owned_async::DirectArgs,options:&Options)->Result<crate::owned_async::InlineOpOutcome,Fault>{
  self.request_inline_payload(callee,receiver,LocalRequestPayload::Inline(args),options)
 }
 fn request_inline_one(&self,callee:&str,receiver:&Value,arg:&Value,options:&Options)->Result<crate::owned_async::InlineOpOutcome,Fault>{
  self.request_inline_payload(callee,receiver,LocalRequestPayload::BorrowedOne(arg),options)
 }
 fn receive_inline(&self,callee:&str,reference:&Value,timeout:&Value,options:&Options)->Result<crate::owned_async::InlineOpOutcome,Fault>{
  self.materialize_handoff_msg();
  self.flush_staged()?;
  use crate::owned_async::InlineOpOutcome;
  let Some(local)=self.local else{return Ok(InlineOpOutcome::Suspend);};
  let Some(owner)=self.owner() else{return Err(Fault::Cancelled);};
  if owner.config.service.is_some()||self.uses_wait_any||options.shared.as_ref().is_some_and(|b|b.is_scoped_work()){
   return Ok(InlineOpOutcome::Suspend);
  }
  let (target_type,handler,unwrap)={
   let mut rc=self.route_caches.borrow_mut();
   let cache=&mut rc.get_or_insert_with(||Box::new(InlineRouteCaches::empty())).recv_cache;
   if cache.target_type!=0&&cache.callee.matches(callee){
    (cache.target_type,cache.handler,cache.unwrap)
   }else{
    let Some(resolved)=local.resolve_direct_receive(callee) else{return Ok(InlineOpOutcome::Suspend);};
    cache.callee.set(callee);cache.target_type=resolved.0;cache.handler=resolved.1;cache.unwrap=resolved.2;
    resolved
   }
  };
  let selected=parse_ref_value(reference)?;
  let Value::U64(milliseconds)=timeout else{return Err(invalid("receive timeout requires u64 milliseconds"));};
  let milliseconds=*milliseconds;
  {
   let mut slot_ref=self.last_direct_ref.borrow_mut();
   if slot_ref.as_ref().is_some_and(|last|last.reference==selected){
    if milliseconds>1_000_000_000_000{
     let _=Instant::now().checked_add(Duration::from_millis(milliseconds)).ok_or_else(||invalid("receive timeout overflow"))?;
    }
    let last=slot_ref.as_ref().unwrap();
    if last.actor_type!=target_type||last.handler!=handler{
     return Err(invalid("receive reply schema differs; message retained at its original position"));
    }
    let last=slot_ref.take().unwrap();if self.actor.direct_refs.get().is_some(){self.actor.last_direct_ref_bytes.store(0,Ordering::Release);}
    return Ok(InlineOpOutcome::Done(format_direct_receive_reply(last.result,unwrap)?));
   }
  }
  let at=Instant::now().checked_add(Duration::from_millis(milliseconds)).ok_or_else(||invalid("receive timeout overflow"))?;
  if let Some(refs)=self.actor.direct_refs.get(){
   let mut guard=lock(refs);
   if let Some(entry)=guard.entries.get_mut(&selected){
    if let Some((res,arrived))=entry.result.take(){
     if arrived>at{
      entry.result=Some((res,arrived));
      drop(guard);
      if unwrap{return Err(Fault::DeadlineExceeded);}
      return Ok(InlineOpOutcome::Done(Some(Value::Ok(Box::new(Value::None)))));
     }
     if entry.actor_type!=target_type||entry.handler!=handler{
      entry.result=Some((res,arrived));
      drop(guard);
      return Err(invalid("receive reply schema differs; message retained at its original position"));
     }
     guard.remove_entry(&selected);
     drop(guard);
     return Ok(InlineOpOutcome::Done(format_direct_receive_reply(res,unwrap)?));
    }
    if milliseconds==0{
     drop(guard);
     if unwrap{return Err(Fault::DeadlineExceeded);}
     return Ok(InlineOpOutcome::Done(Some(Value::Ok(Box::new(Value::None)))));
    }
   }
  }
  Ok(InlineOpOutcome::Suspend)
 }
 fn packet4_read_inline(&self,handle:u64,limit:usize,max_frames:usize)->Option<Option<(Arc<Vec<u8>>,Vec<(u32,u32)>)>>{
  let io=self.actor.env.io.as_ref()?;
  if limit==0||limit>io.max_bytes()||!(1..=cel_net::sockets::MAX_FRAMES).contains(&max_frames){return None;}
  let direct=self.lookup_direct_tcp(handle)?;
  let retry_us=if self.actor.env.scheduler.has_ready_backlog(){0}else{40};
  direct.try_read_frames_slab(self.actor.id,limit,max_frames,retry_us)
 }
 fn packet4_write_inline(&self,handle:u64,frames:&[Value])->cel_net::sockets::DirectWrite{
  let Some(io)=self.actor.env.io.as_ref() else{return cel_net::sockets::DirectWrite::Retry;};
  let max_bytes=io.max_bytes();
  if frames.len()>cel_net::sockets::MAX_FRAMES{return cel_net::sockets::DirectWrite::Retry;}
  let Some(direct)=self.lookup_direct_tcp(handle) else{return cel_net::sockets::DirectWrite::Retry;};
  let mut slices:[&[u8];cel_net::sockets::MAX_FRAMES]=[&[];cel_net::sockets::MAX_FRAMES];
  let mut total=0usize;
  for (i,item) in frames.iter().enumerate(){
   let Value::Bytes(bytes)=item else{return cel_net::sockets::DirectWrite::Retry;};
   total=total.saturating_add(bytes.len());
   if total>max_bytes{return cel_net::sockets::DirectWrite::Retry;}
   slices[i]=bytes.as_slice();
  }
  direct.try_write_frames_partial(self.actor.id,&slices[..frames.len()],max_bytes)
 }
 fn call_inline(&self,callee:&str,receiver:&Value,args:&mut crate::owned_async::DirectArgs,options:&Options)->Result<crate::owned_async::InlineOpOutcome,Fault>{
  self.materialize_handoff_msg();
  self.flush_staged()?;
  use crate::owned_async::InlineOpOutcome;
  let Some(local)=self.local else{return Ok(InlineOpOutcome::Suspend);};
  let Some(owner)=self.owner() else{return Err(Fault::Cancelled);};
  if owner.config.service.is_some()||self.uses_wait_any||options.shared.as_ref().is_some_and(|b|b.is_scoped_work()){
   return Ok(InlineOpOutcome::Suspend);
  }
  let Value::Record(receiver)=receiver else{return Err(invalid("call needs ActorRef"));};
  let [Value::U64(domain),Value::U64(slot)]=receiver.as_slice() else{return Err(invalid("invalid call ActorRef"));};
  let (domain,slot)=(*domain,*slot);
  if domain!=owner.domain(){return Err(invalid("ActorRef belongs to a different VM"));}
  if slot==self.actor.id{return Ok(InlineOpOutcome::Suspend);}
  let (target_type,handler,target)={
   let mut rc=self.route_caches.borrow_mut();
   let cache=&mut rc.get_or_insert_with(||Box::new(InlineRouteCaches::empty())).call_cache;
   if cache.target_type!=0&&cache.callee.matches(callee)&&cache.slot==slot{
    if let Some(target)=cache.target.as_ref(){
     if !target.closed_atomic.load(Ordering::Acquire){
      (cache.target_type,cache.handler,Arc::clone(target))
     }else{
      let Some(target)=owner.directory.get(slot).filter(|a|a.actor_type==cache.target_type) else{
       return Err(invalid("stale ActorRef or Actor type mismatch"));
      };
      cache.target=Some(Arc::clone(&target));
      (cache.target_type,cache.handler,target)
     }
    }else{
     let Some(target)=owner.directory.get(slot).filter(|a|a.actor_type==cache.target_type) else{
      return Err(invalid("stale ActorRef or Actor type mismatch"));
     };
     cache.target=Some(Arc::clone(&target));
     (cache.target_type,cache.handler,target)
    }
   }else{
    let (tt,h)=if cache.target_type!=0&&cache.callee.matches(callee){
     (cache.target_type,cache.handler)
    }else{
     let Some(resolved)=local.resolve_direct_call(callee) else{return Ok(InlineOpOutcome::Suspend);};
     cache.callee.set(callee);cache.target_type=resolved.0;cache.handler=resolved.1;
     resolved
    };
    let Some(target)=owner.directory.get(slot).filter(|a|a.actor_type==tt) else{
     return Err(invalid("stale ActorRef or Actor type mismatch"));
    };
    cache.slot=slot;
    cache.target=Some(Arc::clone(&target));
    (tt,h,target)
   }
  };
  let _gate=target.env.gate.admit(true)?;
  let mut state=match target.state.try_lock(){
   Ok(guard)=>guard,
   Err(std::sync::TryLockError::Poisoned(error))=>error.into_inner(),
   Err(std::sync::TryLockError::WouldBlock)=>return Ok(InlineOpOutcome::Suspend),
  };
  if state.closed||state.stopping||!state.ready{return Ok(InlineOpOutcome::Suspend);}
  if !state.core.is_sync_local_handler(handler){return Ok(InlineOpOutcome::Suspend);}
  if !target.fold_directs_if_ready(&mut state){return Ok(InlineOpOutcome::Suspend);}
  if state.wait.is_none()&&state.direct_receive.is_none()&&state.direct_tcp_read.is_none(){
   let owned_opts;
   let call_opts=if options.cancel.is_some(){
    owned_opts=Options{cancel:None,..options.clone()};
    &owned_opts
   }else{
    options
   };
   match state.core.try_run_local_sync(handler,args.as_slice(),call_opts,256)?{
    crate::async_actor::SyncLocalOutcome::Completed(res)=>{
     target.sync_obs_telemetry(&state.core);
     if res.is_err(){target.close_failed_turn(&mut state);}
     return match res{
      Ok(val)=>Ok(InlineOpOutcome::Done(val)),
      Err(fault)=>Err(fault),
     };
    }
    crate::async_actor::SyncLocalOutcome::Yielded{handler_id,mut frame,revision,reservation}=>{
     let reference=cel_mailbox::Reference::fresh().map_err(|e|invalid(format!("call Ref: {e:?}")))?;
     let refs=self.actor.direct_refs_box();
     let cancel=Arc::new(AtomicBool::new(false));
     lock(&refs).entries.insert(reference,DirectRefEntry{
      actor_type:target_type,handler:handler_id,result:None,reply_bytes:0,waiting:true,
      cancel:Arc::clone(&cancel),target:Arc::downgrade(&target),
     });
     let mut queued_opts=call_opts.clone();
     queued_opts.cancel=Some(cancel);
     frame.adopt_options(&queued_opts);
     let caller_weak=self.actor.this.clone();
     let refs_cb=Arc::clone(&refs);
     let cb:Box<dyn FnOnce(Result<Option<Value>,Fault>)+Send>=Box::new(move |res|{
      let inline_bytes=caller_weak.upgrade().map_or(0,|c|c.last_direct_ref_bytes.load(Ordering::Acquire));
      let wake=lock(&refs_cb).store_reply(&reference,res,Instant::now(),inline_bytes);
      if wake{
       if let Some(caller)=caller_weak.upgrade(){caller.schedule_atomic();}
      }
     });
     state.core.install_yielded_callback(handler_id,frame,revision,reservation,cb);
     state.core.flush_hot_state();
     target.schedule(&mut state);
     self.pending_inline_call.set(Some((reference,target_type,handler_id)));
     return Ok(InlineOpOutcome::Suspend);
    }
    crate::async_actor::SyncLocalOutcome::Fallback=>{}
   }
  }
  Ok(InlineOpOutcome::Suspend)
 }
 fn tcp_read_or_arm_inline(&self,handle:u64,limit:usize,ticket:AwaitTicket,frame_deadline:Option<Instant>)->Result<crate::owned_async::TcpReadInlineOutcome,Fault>{
  let Some(io)=self.actor.env.io.as_ref() else{return Ok(crate::owned_async::TcpReadInlineOutcome::Fallback);};
  if limit==0||limit>io.max_bytes(){return Ok(crate::owned_async::TcpReadInlineOutcome::Fallback);}
  let Some(direct)=self.lookup_direct_tcp(handle) else{return Ok(crate::owned_async::TcpReadInlineOutcome::Fallback);};
  if let Some(d)=frame_deadline{
   if Instant::now()>=d{return Err(Fault::DeadlineExceeded);}
  }
  let actor_id=self.actor.id;
  let read_ticket=to_direct_read_ticket(ticket);
  let mut ticket_armed=false;
  let mut armed_deadline:Option<Instant>=None;
  let timeout_dur=self.actor.env.timeout;
  match direct.try_read_or_arm_with(
   actor_id,
   limit,
   read_ticket,
   ||Arc::new(ActorDirectReadHook(self.actor.this.clone())),
   ||{
    ticket_armed=true;
    self.actor.arm_direct_read_ticket(read_ticket);
    let now=Instant::now();
    let dl=now.checked_add(timeout_dur).map(|t|frame_deadline.map_or(t,|at|at.min(t))).or(frame_deadline);
    armed_deadline=dl;
    dl
   },
   |slice|{
    if slice.len()<=crate::cranelift_jit::binary::INLINE_BIN_CAP{
     let mut buf=[0u8;64];
     buf[..slice.len()].copy_from_slice(slice);
     crate::owned_async::TcpReadInlineOutcome::ImmediateInline{len:slice.len() as u8,buf}
    }else{
     crate::owned_async::TcpReadInlineOutcome::Immediate(
      celc_mir::sum_layout::SharedBytes::from_slice_pooled(slice),
     )
    }
   },
  ){
   cel_net::sockets::DirectReadArmWith::Immediate(outcome)=>{
    if ticket_armed{self.actor.clear_direct_read_ticket();}
    Ok(outcome)
   }
   cel_net::sockets::DirectReadArmWith::Armed=>{
    *self.pending_direct_tcp_read.borrow_mut()=Some(DirectTcpReadWait{
     await_ticket:ticket,
     handle,
     deadline:armed_deadline,
     kind:DirectTcpReadKind::Raw{direct,limit},
    });
    Ok(crate::owned_async::TcpReadInlineOutcome::Armed)
   }
   cel_net::sockets::DirectReadArmWith::Fallback=>{
    if ticket_armed{self.actor.clear_direct_read_ticket();}
    Ok(crate::owned_async::TcpReadInlineOutcome::Fallback)
   }
  }
 }
 fn tcp_write_or_arm_inline(&self,handle:u64,bytes:&celc_mir::sum_layout::SharedBytes,ticket:AwaitTicket,frame_deadline:Option<Instant>)->Result<crate::owned_async::TcpWriteInlineOutcome,Fault>{
  let Some(io)=self.actor.env.io.as_ref() else{return Ok(crate::owned_async::TcpWriteInlineOutcome::Fallback(None));};
  let max_bytes=io.max_bytes();
  if bytes.len()>max_bytes{return Ok(crate::owned_async::TcpWriteInlineOutcome::Fallback(None));}
  let Some(direct)=self.lookup_direct_tcp(handle) else{return Ok(crate::owned_async::TcpWriteInlineOutcome::Fallback(None));};
  if let Some(d)=frame_deadline{
   if Instant::now()>=d{return Err(Fault::DeadlineExceeded);}
  }
  let write_ticket=to_direct_read_ticket(ticket);
  let mut ticket_armed=false;
  let mut armed_deadline:Option<Instant>=None;
  let timeout_dur=self.actor.env.timeout;
  match direct.try_write_or_arm(
   self.actor.id,
   bytes.as_slice(),
   0,
   max_bytes,
   write_ticket,
   ||Arc::new(ActorDirectReadHook(self.actor.this.clone())),
   ||{
    ticket_armed=true;
    self.actor.arm_direct_read_ticket(write_ticket);
    let now=Instant::now();
    let dl=now.checked_add(timeout_dur).map(|t|frame_deadline.map_or(t,|at|at.min(t))).or(frame_deadline);
    armed_deadline=dl;
    dl
   },
  ){
   cel_net::sockets::DirectWriteArm::Complete(written)=>{
    if ticket_armed{self.actor.clear_direct_read_ticket();}
    Ok(crate::owned_async::TcpWriteInlineOutcome::Immediate(written))
   }
   cel_net::sockets::DirectWriteArm::Armed{written}=>{
    *self.pending_direct_tcp_read.borrow_mut()=Some(DirectTcpReadWait{
     await_ticket:ticket,
     handle,
     deadline:armed_deadline,
     kind:DirectTcpReadKind::Write(Box::new(DirectTcpWriteWait{direct,bytes:bytes.clone(),offset:written,max_bytes})),
    });
    Ok(crate::owned_async::TcpWriteInlineOutcome::Armed)
   }
   cel_net::sockets::DirectWriteArm::More{written}=>{
    let now=Instant::now();
    let deadline=now.checked_add(timeout_dur).map(|t|frame_deadline.map_or(t,|at|at.min(t))).or(frame_deadline);
    self.actor.arm_direct_read_ticket(write_ticket);
    self.actor.direct_read_ready.store(DIRECT_READ_READABLE,Ordering::Release);
    *self.pending_direct_tcp_read.borrow_mut()=Some(DirectTcpReadWait{
     await_ticket:ticket,
     handle,
     deadline,
     kind:DirectTcpReadKind::Write(Box::new(DirectTcpWriteWait{direct,bytes:bytes.clone(),offset:written,max_bytes})),
    });
    Ok(crate::owned_async::TcpWriteInlineOutcome::Armed)
   }
   cel_net::sockets::DirectWriteArm::Fallback{written}=>{
    if ticket_armed{self.actor.clear_direct_read_ticket();}
    let partial=(written>0).then(||direct.make_partial_write(bytes.as_slice()[written..].to_vec(),bytes.len()));
    Ok(crate::owned_async::TcpWriteInlineOutcome::Fallback(partial))
   }
  }
 }
 fn tcp_write_slice_or_arm_inline(&self,handle:u64,bytes:&[u8],ticket:AwaitTicket,frame_deadline:Option<Instant>)->Result<crate::owned_async::TcpWriteInlineOutcome,Fault>{
  let Some(io)=self.actor.env.io.as_ref() else{return Ok(crate::owned_async::TcpWriteInlineOutcome::Fallback(None));};
  let max_bytes=io.max_bytes();
  if bytes.len()>max_bytes{return Ok(crate::owned_async::TcpWriteInlineOutcome::Fallback(None));}
  let Some(direct)=self.lookup_direct_tcp(handle) else{return Ok(crate::owned_async::TcpWriteInlineOutcome::Fallback(None));};
  if let Some(d)=frame_deadline{
   if Instant::now()>=d{return Err(Fault::DeadlineExceeded);}
  }
  let write_ticket=to_direct_read_ticket(ticket);
  let mut ticket_armed=false;
  let mut armed_deadline:Option<Instant>=None;
  let timeout_dur=self.actor.env.timeout;
  match direct.try_write_or_arm(
   self.actor.id,
   bytes,
   0,
   max_bytes,
   write_ticket,
   ||Arc::new(ActorDirectReadHook(self.actor.this.clone())),
   ||{
    ticket_armed=true;
    self.actor.arm_direct_read_ticket(write_ticket);
    let now=Instant::now();
    let dl=now.checked_add(timeout_dur).map(|t|frame_deadline.map_or(t,|at|at.min(t))).or(frame_deadline);
    armed_deadline=dl;
    dl
   },
  ){
   cel_net::sockets::DirectWriteArm::Complete(written)=>{
    if ticket_armed{self.actor.clear_direct_read_ticket();}
    Ok(crate::owned_async::TcpWriteInlineOutcome::Immediate(written))
   }
   cel_net::sockets::DirectWriteArm::Armed{written}=>{
    let shared=celc_mir::sum_layout::SharedBytes::from_slice_pooled(bytes);
    *self.pending_direct_tcp_read.borrow_mut()=Some(DirectTcpReadWait{
     await_ticket:ticket,
     handle,
     deadline:armed_deadline,
     kind:DirectTcpReadKind::Write(Box::new(DirectTcpWriteWait{direct,bytes:shared,offset:written,max_bytes})),
    });
    Ok(crate::owned_async::TcpWriteInlineOutcome::Armed)
   }
   cel_net::sockets::DirectWriteArm::More{written}=>{
    let now=Instant::now();
    let deadline=now.checked_add(timeout_dur).map(|t|frame_deadline.map_or(t,|at|at.min(t))).or(frame_deadline);
    self.actor.arm_direct_read_ticket(write_ticket);
    self.actor.direct_read_ready.store(DIRECT_READ_READABLE,Ordering::Release);
    let shared=celc_mir::sum_layout::SharedBytes::from_slice_pooled(bytes);
    *self.pending_direct_tcp_read.borrow_mut()=Some(DirectTcpReadWait{
     await_ticket:ticket,
     handle,
     deadline,
     kind:DirectTcpReadKind::Write(Box::new(DirectTcpWriteWait{direct,bytes:shared,offset:written,max_bytes})),
    });
    Ok(crate::owned_async::TcpWriteInlineOutcome::Armed)
   }
   cel_net::sockets::DirectWriteArm::Fallback{written}=>{
    if ticket_armed{self.actor.clear_direct_read_ticket();}
    let partial=(written>0).then(||direct.make_partial_write(bytes[written..].to_vec(),bytes.len()));
    Ok(crate::owned_async::TcpWriteInlineOutcome::Fallback(partial))
   }
  }
 }
 fn tcp_close_inline(&self,handle:u64)->Option<bool>{
  let io=self.actor.env.io.as_ref()?;
  let closed=io.try_direct_close_for_actor(self.actor.id,handle)?;
  if self.direct_tcp.borrow().as_ref().is_some_and(|(h,_)|*h==handle){
   *self.direct_tcp.borrow_mut()=None;
  }
  {
   let mut newly=self.new_direct_sockets.borrow_mut();
   if let Some(pos)=newly.iter().position(|&h|h==handle){newly.swap_remove(pos);}
   else{self.closed_direct_sockets.borrow_mut().push(handle);}
  }
  Some(closed)
 }
 fn tcp_set_nodelay_inline(&self,handle:u64,enabled:bool)->Option<bool>{
  let direct=self.lookup_direct_tcp(handle)?;
  if direct.owner_actor_id()!=self.actor.id||direct.is_closed(){return None;}
  direct.set_nodelay_direct(enabled).ok().map(|()|true)
 }
 fn tcp_connect_or_arm_inline(&self,addr:&str,ticket:AwaitTicket,frame_deadline:Option<Instant>)->Result<crate::owned_async::TcpConnectInlineOutcome,Fault>{
  if self.scope.borrow().is_some()||addr.len()>128||addr.contains('\0'){
   return Ok(crate::owned_async::TcpConnectInlineOutcome::Fallback);
  }
  let Ok(sock_addr)=addr.parse::<std::net::SocketAddr>() else{
   return Ok(crate::owned_async::TcpConnectInlineOutcome::Fallback);
  };
  let Some(io)=self.actor.env.io.as_ref() else{
   return Ok(crate::owned_async::TcpConnectInlineOutcome::Fallback);
  };
  let now=Instant::now();
  let timeout=now.checked_add(self.actor.env.timeout).ok_or_else(||invalid("await timeout overflow"))?;
  let deadline=frame_deadline.map_or(timeout,|at|at.min(timeout));
  if now>=deadline{return Err(Fault::DeadlineExceeded);}
  let connect_ticket=to_direct_read_ticket(ticket);
  self.actor.arm_direct_read_ticket(connect_ticket);
  match io.start_direct_connect(sock_addr,self.actor.id,Some(deadline),connect_ticket,||Arc::new(ActorDirectReadHook(self.actor.this.clone()))){
   Ok(crate::std_io::DirectConnectStart::Connected(new_handle,direct))=>{
    self.actor.clear_direct_read_ticket();
    self.actor.mark_used_io();
    if let Some(actor_arc)=self.actor.this.upgrade(){
     io.finish_direct_connect_owner(new_handle,&actor_arc,None);
     self.new_direct_sockets.borrow_mut().push(new_handle);
     *self.direct_tcp.borrow_mut()=Some((new_handle,direct));
     Ok(crate::owned_async::TcpConnectInlineOutcome::Immediate(new_handle))
    }else{
     io.abort_direct_connect(new_handle,&direct);
     Err(Fault::Cancelled)
    }
   }
   Ok(crate::std_io::DirectConnectStart::Armed(new_handle,direct))=>{
    self.actor.mark_used_io();
    *self.pending_direct_tcp_read.borrow_mut()=Some(DirectTcpReadWait{
     await_ticket:ticket,
     handle:new_handle,
     deadline:Some(deadline),
     kind:DirectTcpReadKind::Connect(direct),
    });
    Ok(crate::owned_async::TcpConnectInlineOutcome::Armed)
   }
   Err(err)=>{
    self.actor.clear_direct_read_ticket();
    self.actor.mark_used_io();
    Ok(crate::owned_async::TcpConnectInlineOutcome::Err(err.to_string().chars().take(1024).collect()))
   }
  }
 }
 fn dns_resolve_inline(&self,host:&str,port:u64)->Option<Result<String,Fault>>{
  self.actor.env.io.as_ref()?.try_dns_resolve_inline_raw(host,port)
 }
 fn dns_resolve_inline_buf(&self,host:&str,port:u64,out:&mut [u8;64])->Option<Result<usize,Fault>>{
  self.actor.env.io.as_ref()?.try_dns_resolve_inline_buf(host,port,out)
 }
 fn store_get_inline(&self,handle:u64,key:&[u8])->Option<Result<Result<Option<celc_mir::sum_layout::SharedBytes>,String>,Fault>>{
  self.actor.env.io.as_ref()?.try_store_get_inline_raw(handle,key)
 }
 fn store_read_inline(&self,handle:u64,seq:u64)->Option<Result<Result<Option<celc_mir::sum_layout::SharedBytes>,String>,Fault>>{
  self.actor.env.io.as_ref()?.try_store_read_seq_inline_raw(handle,seq)
 }
 fn store_put_inline(&self,handle:u64,key:&[u8],value:&[u8])->Option<Result<Result<bool,String>,Fault>>{
  if self.scope.borrow().is_some(){return None;}
  self.actor.env.io.as_ref()?.try_store_put_inline_raw(handle,key,value)
 }
 fn store_append_inline(&self,handle:u64,value:&[u8])->Option<Result<Result<u64,String>,Fault>>{
  if self.scope.borrow().is_some(){return None;}
  self.actor.env.io.as_ref()?.try_store_append_inline_raw(handle,value)
 }
 fn store_remove_inline(&self,handle:u64,key:&[u8])->Option<Result<Result<bool,String>,Fault>>{
  if self.scope.borrow().is_some(){return None;}
  self.actor.env.io.as_ref()?.try_store_remove_inline_raw(handle,key)
 }
 fn udp_send_inline(&self,handle:u64,ip:&str,port:u64,data:&[u8])->Result<crate::owned_async::UdpSendInlineOutcome,Fault>{
  if self.scope.borrow().is_some(){
   return Ok(crate::owned_async::UdpSendInlineOutcome::Fallback);
  }
  let Some(io)=self.actor.env.io.as_ref() else{
   return Ok(crate::owned_async::UdpSendInlineOutcome::Fallback);
  };
  if io.is_closed()||data.len()>io.max_bytes(){
   return Ok(crate::owned_async::UdpSendInlineOutcome::Fallback);
  }
  let Some(udp)=io.lookup_direct_udp(handle) else{
   return Ok(crate::owned_async::UdpSendInlineOutcome::Fallback);
  };
  let target=match (parse_udp_ip_cached(ip),u16::try_from(port)){
   (Ok(addr),Ok(p))=>Ok(std::net::SocketAddr::new(addr,p)),
   (Err(_),_)=>Err("expected numeric IP address".to_string()),
   (_,Err(_))=>Err("port outside 0..65535".to_string()),
  };
  match target{
   Err(msg)=>{
    self.actor.mark_used_io();
    Ok(crate::owned_async::UdpSendInlineOutcome::Err(msg))
   }
   Ok(addr)=>match udp.try_send_to(data,addr){
    Ok(n)=>{
     self.actor.mark_used_io();
     Ok(crate::owned_async::UdpSendInlineOutcome::Immediate(n as u64))
    }
    Err(e) if e.kind()==std::io::ErrorKind::WouldBlock=>Ok(crate::owned_async::UdpSendInlineOutcome::Fallback),
    Err(e)=>{
     self.actor.mark_used_io();
     Ok(crate::owned_async::UdpSendInlineOutcome::Err(e.to_string()))
    }
   },
  }
 }
 fn udp_recv_or_arm_inline(&self,handle:u64,requested:u64,ticket:AwaitTicket,frame_deadline:Option<Instant>)->Result<crate::owned_async::UdpRecvInlineOutcome,Fault>{
  if self.scope.borrow().is_some(){
   return Ok(crate::owned_async::UdpRecvInlineOutcome::Fallback);
  }
  let Some(io)=self.actor.env.io.as_ref() else{
   return Ok(crate::owned_async::UdpRecvInlineOutcome::Fallback);
  };
  if io.is_closed(){
   return Ok(crate::owned_async::UdpRecvInlineOutcome::Fallback);
  }
  if let Some(d)=frame_deadline{
   if Instant::now()>=d{return Err(Fault::DeadlineExceeded);}
  }
  let cap=io.max_bytes().min(65535);
  let limit=if requested==0{
   cap
  }else{
   match usize::try_from(requested).ok().filter(|n|*n<=cap){
    Some(n)=>n,
    None=>{
     self.actor.mark_used_io();
     return Ok(crate::owned_async::UdpRecvInlineOutcome::Err("UDP receive limit exceeds byte budget".to_string()));
    }
   }
  };
  let Some(udp)=io.lookup_direct_udp(handle) else{
   return Ok(crate::owned_async::UdpRecvInlineOutcome::Fallback);
  };
  let read_ticket=to_direct_read_ticket(ticket);
  let timeout_dur=self.actor.env.timeout;
  let mut ticket_armed=false;
  let mut armed_deadline:Option<Instant>=None;
  match udp.try_recv_or_arm_with(
   self.actor.id,
   limit,
   read_ticket,
   ||Arc::new(ActorDirectReadHook(self.actor.this.clone())),
   ||{
    ticket_armed=true;
    self.actor.arm_direct_read_ticket(read_ticket);
    let now=Instant::now();
    let dl=now.checked_add(timeout_dur).map(|t|frame_deadline.map_or(t,|at|at.min(t))).or(frame_deadline);
    armed_deadline=dl;
    dl
   },
   celc_mir::sum_layout::SharedBytes::from_slice_pooled,
  ){
   cel_net::sockets::DirectUdpRecvArm::Immediate{from,bytes}=>{
    if ticket_armed{self.actor.clear_direct_read_ticket();}
    self.actor.mark_used_io();
    Ok(crate::owned_async::UdpRecvInlineOutcome::Immediate{
     from_ip:format_udp_ip_cached(from.ip()),
     from_port:from.port().into(),
     bytes,
    })
   }
   cel_net::sockets::DirectUdpRecvArm::Err(msg)=>{
    if ticket_armed{self.actor.clear_direct_read_ticket();}
    self.actor.mark_used_io();
    Ok(crate::owned_async::UdpRecvInlineOutcome::Err(msg))
   }
   cel_net::sockets::DirectUdpRecvArm::Armed=>{
    self.actor.mark_used_io();
    *self.pending_direct_tcp_read.borrow_mut()=Some(DirectTcpReadWait{
     await_ticket:ticket,
     handle,
     deadline:armed_deadline,
     kind:DirectTcpReadKind::UdpRecv(Box::new(DirectUdpRecvWait{udp,limit,requested})),
    });
    Ok(crate::owned_async::UdpRecvInlineOutcome::Armed)
   }
   cel_net::sockets::DirectUdpRecvArm::Fallback=>{
    if ticket_armed{self.actor.clear_direct_read_ticket();}
    Ok(crate::owned_async::UdpRecvInlineOutcome::Fallback)
   }
  }
 }
 fn ws_send_inline(&self,handle:u64,opcode:u64,body:&celc_mir::sum_layout::SharedBytes)->Result<crate::owned_async::WsSendInlineOutcome,Fault>{
  if self.scope.borrow().is_some(){
   return Ok(crate::owned_async::WsSendInlineOutcome::Fallback);
  }
  let Some(io)=self.actor.env.io.as_ref() else{
   return Ok(crate::owned_async::WsSendInlineOutcome::Fallback);
  };
  if io.is_closed()||body.len()>io.max_bytes(){
   return Ok(crate::owned_async::WsSendInlineOutcome::Fallback);
  }
  let Some(session)=io.lookup_direct_ws(handle,self.actor.id) else{
   return Ok(crate::owned_async::WsSendInlineOutcome::Fallback);
  };
  match session.try_send_inline(opcode,body.clone(),io.max_bytes()){
   Some(Ok(()))=>{
    self.actor.mark_used_io();
    Ok(crate::owned_async::WsSendInlineOutcome::Immediate(true))
   }
   Some(Err(msg))=>{
    io.close_protocol_handle(handle,"ws",self.actor.id);
    self.actor.mark_used_io();
    Ok(crate::owned_async::WsSendInlineOutcome::Err(msg))
   }
   None=>Ok(crate::owned_async::WsSendInlineOutcome::Fallback),
  }
 }
 fn ws_recv_or_arm_inline(&self,handle:u64,ticket:AwaitTicket,frame_deadline:Option<Instant>)->Result<crate::owned_async::WsRecvInlineOutcome,Fault>{
  #[cfg(not(target_os="linux"))]
  {
   let _=(handle,ticket,frame_deadline);
   return Ok(crate::owned_async::WsRecvInlineOutcome::Fallback);
  }
  #[cfg(target_os="linux")]
  {
   if self.scope.borrow().is_some(){
    return Ok(crate::owned_async::WsRecvInlineOutcome::Fallback);
   }
   let Some(io)=self.actor.env.io.as_ref() else{
    return Ok(crate::owned_async::WsRecvInlineOutcome::Fallback);
   };
   if io.is_closed(){
    return Ok(crate::owned_async::WsRecvInlineOutcome::Fallback);
   }
   if let Some(d)=frame_deadline{
    if Instant::now()>=d{return Err(Fault::DeadlineExceeded);}
   }
   let Some(session)=io.lookup_direct_ws(handle,self.actor.id) else{
    return Ok(crate::owned_async::WsRecvInlineOutcome::Fallback);
   };
   let read_ticket=to_direct_read_ticket(ticket);
   let timeout_dur=self.actor.env.timeout;
   let mut ticket_armed=false;
   let mut armed_deadline:Option<Instant>=None;
   match session.try_recv_or_arm(
    self.actor.id,
    read_ticket,
    ||Arc::new(ActorDirectReadHook(self.actor.this.clone())),
    ||{
     ticket_armed=true;
     self.actor.arm_direct_read_ticket(read_ticket);
     let now=Instant::now();
     let dl=now.checked_add(timeout_dur).map(|t|frame_deadline.map_or(t,|at|at.min(t))).or(frame_deadline);
     armed_deadline=dl;
     dl
    },
   ){
    cel_net::sockets::DirectFdArm::Immediate(Ok((opcode,body)))=>{
     if ticket_armed{self.actor.clear_direct_read_ticket();}
     if opcode==8{io.close_protocol_handle(handle,"ws",self.actor.id);}
     self.actor.mark_used_io();
     Ok(crate::owned_async::WsRecvInlineOutcome::Immediate{opcode,body})
    }
    cel_net::sockets::DirectFdArm::Immediate(Err(msg))=>{
     if ticket_armed{self.actor.clear_direct_read_ticket();}
     io.close_protocol_handle(handle,"ws",self.actor.id);
     self.actor.mark_used_io();
     Ok(crate::owned_async::WsRecvInlineOutcome::Err(msg))
    }
    cel_net::sockets::DirectFdArm::Armed=>{
     self.actor.mark_used_io();
     *self.pending_direct_tcp_read.borrow_mut()=Some(DirectTcpReadWait{
      await_ticket:ticket,
      handle,
      deadline:armed_deadline,
      kind:DirectTcpReadKind::WsRecv(Box::new(DirectWsRecvWait{session})),
     });
     Ok(crate::owned_async::WsRecvInlineOutcome::Armed)
    }
    cel_net::sockets::DirectFdArm::Fallback=>{
     if ticket_armed{self.actor.clear_direct_read_ticket();}
     Ok(crate::owned_async::WsRecvInlineOutcome::Fallback)
    }
   }
  }
 }
 fn protocol_inline_or_park(
  &self,
  callee:&str,
  args:&[Value],
  result_shape:Option<&ValueShape>,
  ticket:AwaitTicket,
  frame_deadline:Option<Instant>,
 )->Result<crate::owned_async::ProtocolDirectOutcome,Fault>{
  if self.scope.borrow().is_some(){
   return Ok(crate::owned_async::ProtocolDirectOutcome::Fallback);
  }
  let Some(io)=self.actor.env.io.as_ref() else{
   return Ok(crate::owned_async::ProtocolDirectOutcome::Fallback);
  };
  let now=Instant::now();
  if let Some(d)=frame_deadline{
   if now>=d{return Err(Fault::DeadlineExceeded);}
  }
  let (proto_callee,proto_args,timeout_ms)=if celc_async_mir::builtins::protocol_signature(callee).is_some(){
   (callee,args,None)
  }else if let Some(base)=celc_async_mir::builtins::timeout_base(callee){
   if celc_async_mir::builtins::protocol_signature(base).is_some(){
    if let Some(Value::U64(ms))=args.last(){
     if *ms>0{
      (base,&args[..args.len()-1],Some(*ms))
     }else{
      return Ok(crate::owned_async::ProtocolDirectOutcome::Fallback);
     }
    }else{
     return Ok(crate::owned_async::ProtocolDirectOutcome::Fallback);
    }
   }else{
    return Ok(crate::owned_async::ProtocolDirectOutcome::Fallback);
   }
  }else{
   return Ok(crate::owned_async::ProtocolDirectOutcome::Fallback);
  };
  let Some(actor_arc)=self.actor.this.upgrade() else{
   return Ok(crate::owned_async::ProtocolDirectOutcome::Fallback);
  };
  let (deadline,deadline_is_fault)=if let Some(ms)=timeout_ms{
   let op_d=now.checked_add(Duration::from_millis(ms));
   match (frame_deadline,op_d){
    (Some(a),Some(o))=>(Some(a.min(o)),a<=o),
    (Some(a),None)=>(Some(a),true),
    (None,Some(o))=>(Some(o),false),
    (None,None)=>(None,false),
   }
  }else if matches!(proto_callee,"std::http2::accept_request"|"std::http3::accept_request"){
   (frame_deadline,frame_deadline.is_some())
  }else{
   let def_d=now.checked_add(self.actor.env.timeout);
   match (frame_deadline,def_d){
    (Some(a),Some(o))=>(Some(a.min(o)),a<=o),
    (Some(a),None)=>(Some(a),true),
    (None,Some(o))=>(Some(o),false),
    (None,None)=>(None,false),
   }
  };
  let can_direct_park=!self.actor.cancel_pending.load(Ordering::Acquire);
  let read_ticket=to_direct_read_ticket(ticket);
  let mut armed=false;
  let outcome=io.try_protocol_inline_or_park(
   proto_callee,
   proto_args,
   result_shape,
   &actor_arc,
   None,
   deadline,
   deadline_is_fault,
   can_direct_park,
   ||{
    armed=true;
    self.actor.arm_direct_read_ticket(read_ticket);
    encode_direct_read_token(read_ticket.invocation,read_ticket.ordinal)
   },
  );
  match outcome{
   crate::std_io::ProtocolInlineOutcome::Ready(res)=>{
    if armed{self.actor.clear_direct_read_ticket();}
    let val=res?;
    self.actor.mark_used_io();
    Ok(crate::owned_async::ProtocolDirectOutcome::Ready(val))
   }
   crate::std_io::ProtocolInlineOutcome::Parked(slot)=>{
    self.actor.mark_used_io();
    *self.pending_direct_tcp_read.borrow_mut()=Some(DirectTcpReadWait{
     await_ticket:ticket,
     handle:0,
     deadline,
     kind:DirectTcpReadKind::Protocol(slot),
    });
    Ok(crate::owned_async::ProtocolDirectOutcome::Parked)
   }
   crate::std_io::ProtocolInlineOutcome::Fallback=>{
    if armed{self.actor.clear_direct_read_ticket();}
    Ok(crate::owned_async::ProtocolDirectOutcome::Fallback)
   }
  }
 }
}
impl ScheduledActor{
 fn wake_local(&self){if let Some(local)=self.env.local.get(){local.wake_if_inflight();}}
 /// Admit after already published directs. Capture the FIFO boundary under the
 /// consumer lock; the token survives another worker draining while we yield.
 fn lock_and_fold_directs(&self)->std::sync::MutexGuard<'_,State>{
  let mut state=lock(&self.state);
  let boundary=unsafe{self.direct_inbox.snapshot_boundary()};
  let mut spins=0u32;
  loop{
   if state.closed||state.stopping||unsafe{self.direct_inbox.try_drain_until(boundary,|msg|{
    Self::enqueue_ingress(&mut state,msg);
   })}{
    return state;
   }
   drop(state);
   if spins<32{std::hint::spin_loop();spins+=1;}else{std::thread::yield_now();}
   state=lock(&self.state);
  }
 }
 fn fold_directs_if_ready(&self,state:&mut State)->bool{
  unsafe{self.direct_inbox.try_drain_snapshot(|msg|{
   Self::enqueue_ingress(state,msg);
  })}
 }
 fn enqueue_ingress(state:&mut State,msg:Ingress){
  match msg{
   Ingress::Send(msg)=>{
    let (options,reservation)=match msg.extra{
     Some(extra)=>(extra.options.map(|options|*options),extra.reservation),
     None=>(None,None),
    };
    let _=state.core.admit_direct_send(msg.handler,msg.arguments,options,reservation);
   },
   Ingress::SendU64{handler,value}=>{
    let _=state.core.admit_direct_send(handler,crate::owned_async::DirectArgs::One(Value::U64(value)),None,None);
   },
   Ingress::SendScalars{handler,meta,values}=>{
    let scalars=crate::owned_async::InlineScalars{meta,values};
    let _=state.core.admit_direct_send(handler,scalars.into_direct_args(),None,None);
   },
   Ingress::SendFlat{handler,payload}=>{
    let _=state.core.admit_direct_send(handler,payload.into_direct_args(),None,None);
   },
   Ingress::Host(key)=>{
    if let Some(queued)=state.deferred_host.as_mut().and_then(|calls|calls.remove(&key)){
     if !queued.cancelled(){state.core.queue_reported(queued);}
    }
   }
  }
 }
 fn drain_direct_inbox(&self,state:&mut State){
  // Never wait for a preempted publisher on the scheduler path.
  let mut popped=0usize;
  for _ in 0..512{
   let Some(msg)=(unsafe{self.direct_inbox.pop_ready()}) else{break;};
   popped+=1;
   Self::enqueue_ingress(state,msg);
  }
  if popped>0{unsafe{self.direct_inbox.note_popped_unbounded(popped,self.direct_inbox.is_empty_consumer());}}
 }
 #[inline]
 fn wait_for_next_direct(&self)->bool{
  if self.env.scheduler.worker_count()<=1{return false;}
  // Only wait briefly when a producer has already exchanged `head` and is
  // mid-link (`!is_empty_consumer()`), avoiding spurious `again=true` re-runs
  // without wasting cycles on genuinely empty inboxes.
  if unsafe{self.direct_inbox.is_empty_consumer()}{return false;}
  for _ in 0..16u32{
   if unsafe{self.direct_inbox.has_ready_consumer()}{return true;}
   std::hint::spin_loop();
  }
  unsafe{self.direct_inbox.has_ready_consumer()}
 }
 fn drive_locked(&self,state:&mut State,budget:usize)->(bool,bool){
  let (again,notify,_)=self.drive_with_turn_limit_handoff(state,budget,512,false,None);
  (again,notify)
 }
 fn drive_with_turn_limit(&self,state:&mut State,budget:usize,max_turns:usize)->(bool,bool){
  let (again,notify,_)=self.drive_with_turn_limit_handoff(state,budget,max_turns,false,None);
  (again,notify)
 }
 fn try_drive_direct_u64_handoff(
  &self,
  state:&mut State,
  handler:u32,
  value:u64,
  budget:usize,
  allow_handoff:bool,
  cached_owner:Option<&Arc<Owner>>,
 )->Result<(bool,Option<PendingHandoff>),()>{
  if state.closed{
   state.scheduled=false;
   self.scheduled_atomic.store(false,Ordering::Release);
   return Ok((false,None));
  }
  let Some(owner)=cached_owner else{return Err(());};
  let Some(local)=self.env.local.get() else{return Err(());};
  if self.env.trace.is_enabled()
   ||owner.config.service.is_some()
   ||state.stopping
   ||state.wait.is_some()
   ||state.direct_receive.is_some()
   ||state.direct_tcp_read.is_some()
   ||self.cancel_pending.load(Ordering::Acquire)
   ||self.env.gate.pauses_shell_type(self.actor_type)
   ||self.env.gate.pause_release_mailbox.load(Ordering::Acquire)
   ||!state.core.can_fast_direct()
   ||!unsafe{self.direct_inbox.is_empty_consumer()}
   ||!state.core.has_send_leaf_hot(handler)
  {
   return Err(());
  }
  let mut leaf_reported=false;
  let (ran,handoff)={
   let host=FastLeafSendHost{
    actor:self,
    owner,
    local,
    op_cache:std::cell::RefCell::new(&mut state.op_cache),
    allow_handoff,
    handoff:std::cell::RefCell::new(None),
   };
   let ok=state.core.try_run_direct_leaf_u64(handler,value,budget as u32,Some(&host),&mut leaf_reported).is_some();
   let next=host.handoff.borrow_mut().take();
   (ok,next)
  };
  if !ran{
   if let Some(next)=handoff{next.enqueue_or_drop();}
   return Err(());
  }
  state.core.finish_scheduled_hot_state(false);
  state.scheduled=false;
  self.scheduled_atomic.swap(false,Ordering::SeqCst);
  if (!unsafe{self.direct_inbox.is_empty_consumer()}||self.cancel_pending.load(Ordering::Acquire))
   &&self.scheduled_atomic.compare_exchange(false,true,Ordering::AcqRel,Ordering::Acquire).is_ok()
  {
   state.scheduled=true;
   return Ok((true,handoff));
  }
  Ok((false,handoff))
 }
 fn drive_with_turn_limit_handoff(&self,state:&mut State,budget:usize,max_turns:usize,allow_handoff:bool,cached_owner:Option<&Arc<Owner>>)->(bool,bool,Option<PendingHandoff>){
  if state.closed{state.scheduled=false;self.scheduled_atomic.store(false,Ordering::Release);return (false,false,None);}
  if self.suspended.load(Ordering::Acquire){
   state.scheduled=false;self.scheduled_atomic.swap(false,Ordering::SeqCst);
   if !self.suspended.load(Ordering::Acquire)&&self.scheduled_atomic.compare_exchange(false,true,Ordering::AcqRel,Ordering::Acquire).is_ok(){
    state.scheduled=true;return (true,false,None);
   }
   return (false,false,None);
  }
  // A suspended Handler cannot observe its cancel flag by polling itself.
  // Retire marked queued calls and the matching active turn on its own
  // worker, before consulting either wait registry or direct reply slots.
  if self.cancel_pending.load(Ordering::Acquire)&&self.cancel_pending.swap(false,Ordering::AcqRel){
   if state.core.cancel_marked_requests(){self.retire_wait(state);}
   if state.stopping&&state.core.pending()==0{self.close_locked(state);return (false,true,None);}
  }
  if !state.core.can_fast_direct(){self.drain_direct_inbox(state);}
  if self.env.gate.pause.load(Ordering::Acquire)&&state.wait.as_ref().is_some_and(|slot|slot.is_parkable_control_wait())&&state.core.parked_control(){
   state.scheduled=false;self.scheduled_atomic.swap(false,Ordering::SeqCst);
   let rearm=(!self.env.gate.pause.load(Ordering::Acquire)||self.cancel_pending.load(Ordering::Acquire))
    &&self.scheduled_atomic.compare_exchange(false,true,Ordering::AcqRel,Ordering::Acquire).is_ok();
   if rearm{state.scheduled=true;}
   return (rearm,false,None);
  }
  self.sync_obs_telemetry(&state.core);
  if !self.consume(state){
   let st=state.core.statistics();
   self.obs_peak_memory_bytes.store(st.peak_memory_bytes,Ordering::Relaxed);
   self.obs_fuel_used.store(st.fuel_used,Ordering::Relaxed);
   self.obs_steps.store(st.steps,Ordering::Relaxed);
   self.obs_max_depth.store(st.max_depth,Ordering::Relaxed);
   self.obs_version.store(state.core.code_image().version,Ordering::Relaxed);
   state.scheduled=false;
   self.scheduled_atomic.swap(false,Ordering::SeqCst);
   // A direct reply or lock-free I/O readiness edge can arrive between consume() and clearing the token.
   let direct_ready=(state.direct_tcp_read.is_some()&&self.direct_read_ready.load(Ordering::SeqCst)!=DIRECT_READ_WAIT)
    ||state.direct_receive.as_ref().is_some_and(|w|
    self.direct_refs.get().is_some_and(|r|lock(r).entries.get(&w.reference).is_some_and(|e|e.result.is_some())));
   if (direct_ready||self.cancel_pending.load(Ordering::Acquire))&&self.scheduled_atomic.compare_exchange(false,true,Ordering::AcqRel,Ordering::Acquire).is_ok(){
    state.scheduled=true;return (true,false,None);
   }
   return (false,false,None);
  }
  if self.close_failed_turn(state){return (false,true,None);}
  let slice=budget as u32;
  let send_ctx=Some(InlineSendCtx::new(self,state.core.plan_uses_wait_any(),state.core.current_lifetime(),state.last_direct_ref.take(),state.process_dict.take(),state.cached_table.take(),state.cached_direct_tcp.take(),state.op_cache.take()).with_handoff(allow_handoff,cached_owner).with_staged(state.staged_batch.take()));
  let send_host=send_ctx.as_ref().map(|c|c as &dyn crate::owned_async::DirectSendHost);
  let mut burst:Option<Box<crate::async_actor::FastBurst>>=state.core.take_cached_burst();
  let mut notify_local=false;
  let mut popped_direct=0usize;
  // Bound the aggregate work of a burst, not just each individual Handler.
  // A bulk primitive remains cooperative; this is not native preemption.
  // Amortize short handlers even with other jobs ready. A handler that
  // exhausts its individual slice still yields immediately below.
  let multiplier=if self.env.scheduler.has_ready_backlog(){4}else{8};
  let mut burst_remaining=(slice as u64).saturating_mul(multiplier);
  let mut leaf_reported=false;
  let mut leaf_streak=0u32;
  for _ in 0..max_turns{
   if burst_remaining==0{break;}
   let slice=slice.min(burst_remaining.min(u64::from(u32::MAX)) as u32);
   if leaf_streak==0{
    let at_boundary=state.core.at_handler_boundary();
    if !state.stopping&&at_boundary&&
     (self.env.gate.pauses_shell_type(self.actor_type)||self.env.gate.pause_release_mailbox.load(Ordering::Acquire)){
     if let Some(ctx)=&send_ctx{
      if ctx.created_resources.get(){state.owns_resources=true;}
      if let Some(last)=ctx.take_last_ref(){state.last_direct_ref=Some(last);}
      state.process_dict=ctx.take_process_dict();
      if let Some(slot)=ctx.take_cached_table(){state.cached_table=Some(slot);}
   if let Some((h,dt))=ctx.take_direct_tcp(){if !dt.is_closed(){state.cached_direct_tcp=Some((h,dt));}}
   ctx.drain_new_direct_sockets(state);
   if let Some(oc)=ctx.take_op_cache(){state.op_cache=Some(oc);}
     }
     if popped_direct>0{
      let inbox_empty=unsafe{self.direct_inbox.is_empty_consumer()};
      unsafe{self.direct_inbox.note_popped_unbounded(popped_direct,inbox_empty);}
     }
     state.core.put_cached_burst(burst);state.core.flush_hot_state();
     state.scheduled=false;self.scheduled_atomic.swap(false,Ordering::SeqCst);
     let still_paused=self.env.gate.pauses_shell_type(self.actor_type)||self.env.gate.pause_release_mailbox.load(Ordering::Acquire);
     let rearm=(!still_paused||self.cancel_pending.load(Ordering::Acquire))
      &&self.scheduled_atomic.compare_exchange(false,true,Ordering::AcqRel,Ordering::Acquire).is_ok();
     if rearm{state.scheduled=true;}
     return (rearm,notify_local,None);
    }
   }
   let fast_direct=leaf_streak>0||state.core.can_fast_direct();
   // A synchronous effect can return after only a few reductions. Charge this
   // poll's actual work, including size-dependent fuel, against the shared burst.
   let fuel_before=if fast_direct||state.core.at_handler_boundary(){0}else{state.core.statistics().fuel_used};
   let polled=if fast_direct{
    let next_direct=unsafe{self.direct_inbox.pop_ready()}.or_else(||{
     if popped_direct>0&&!state.stopping&&self.wait_for_next_direct(){
      unsafe{self.direct_inbox.pop_ready()}
     }else{None}
    });
    match next_direct{
     Some(Ingress::SendU64{handler,value})=>{
      popped_direct+=1;
      let fallback_value=if !state.stopping{
       let mut extra_popped=0usize;
       let u64_budget=burst_remaining.min(u64::from(u32::MAX)) as u32;
       match state.core.try_run_direct_leaf_u64_batch(handler,value,u64_budget,send_host,&mut leaf_reported,||{
        let pred=|msg:&Ingress|matches!(msg,Ingress::SendU64{handler:h,..} if *h==handler);
        if let Some(Ingress::SendU64{value,..})=unsafe{self.direct_inbox.pop_ready_if(pred)}{
         extra_popped+=1;return Some(value);
        }
        None
       }){
        Ok((used,leftover))=>{
         popped_direct+=extra_popped;
         burst_remaining=burst_remaining.saturating_sub(used);
         leaf_streak=(leaf_streak+1)&63;
         if let Some(v)=leftover{Some(v)}else{continue;}
        }
        Err(v)=>Some(v),
       }
      }else{
       Some(value)
      };
      let value=fallback_value.unwrap();
      leaf_streak=0;
      let arguments=crate::owned_async::DirectArgs::One(Value::U64(value));
      match state.core.run_direct_fast(handler,arguments,None,slice,send_host,&mut burst){
       Ok(polled)=>polled,
       Err(arguments)=>{
        let _=state.core.admit_direct_send(handler,arguments,None,None);
        state.core.poll_with_send_burst(slice,send_host,&mut burst)
       }
      }
     },
     Some(Ingress::SendScalars{handler,meta,values})=>{
      popped_direct+=1;
      let scalars=crate::owned_async::InlineScalars{meta,values};
      if !state.stopping{
       if let Some(used)=state.core.try_run_direct_leaf_scalars(handler,scalars,slice,send_host,&mut leaf_reported){
        burst_remaining=burst_remaining.saturating_sub(used);
        leaf_streak=(leaf_streak+1)&63;
        continue;
       }
      }
      leaf_streak=0;
      let arguments=scalars.into_direct_args();
      match state.core.run_direct_fast(handler,arguments,None,slice,send_host,&mut burst){
       Ok(polled)=>polled,
       Err(arguments)=>{
        let _=state.core.admit_direct_send(handler,arguments,None,None);
        state.core.poll_with_send_burst(slice,send_host,&mut burst)
       }
      }
     },
     Some(Ingress::SendFlat{handler,payload})=>{
      popped_direct+=1;
      let fallback_payload=if !state.stopping{
       let mut extra_popped=0usize;
       let flat_budget=burst_remaining.min(u64::from(u32::MAX)) as u32;
       let flat_pending=&mut state.flat_pending;
       match state.core.try_run_direct_leaf_flat_batch(handler,payload,flat_budget,&mut leaf_reported,||{
        let pred=|msg:&Ingress|matches!(msg,Ingress::SendFlat{handler:h,..} if *h==handler);
        if let Some(Ingress::SendFlat{payload,..})=unsafe{self.direct_inbox.pop_ready_if(pred)}{
         extra_popped+=1;return Some(payload);
        }
        if !unsafe{self.direct_inbox.has_ready_consumer()}&&self.wait_for_next_direct(){
         if let Some(Ingress::SendFlat{payload,..})=unsafe{self.direct_inbox.pop_ready_if(pred)}{
          extra_popped+=1;return Some(payload);
         }
        }
        None
       },|p|flat_pending.retire(p,&self.flat_recycle)){
        Ok((used,leftover))=>{
         popped_direct+=extra_popped;
         burst_remaining=burst_remaining.saturating_sub(used);
         leaf_streak=(leaf_streak+1)&63;
         if let Some(p)=leftover{Some(p)}else{continue;}
        }
        Err(p)=>Some(p),
       }
      }else{
       Some(payload)
      };
      let payload=fallback_payload.unwrap();
      leaf_streak=0;
      let arguments=payload.into_direct_args();
      match state.core.run_direct_fast(handler,arguments,None,slice,send_host,&mut burst){
       Ok(polled)=>polled,
       Err(arguments)=>{
        let _=state.core.admit_direct_send(handler,arguments,None,None);
        state.core.poll_with_send_burst(slice,send_host,&mut burst)
       }
      }
     },
     Some(Ingress::Send(msg))=>{
      popped_direct+=1;
      if !state.stopping&&msg.extra.is_none(){
       if let Some(used)=state.core.try_run_direct_leaf(msg.handler,&msg.arguments,slice,&mut leaf_reported){
        burst_remaining=burst_remaining.saturating_sub(used);
        leaf_streak=(leaf_streak+1)&63;
        continue;
       }
      }
      leaf_streak=0;
      let (options,reservation)=match msg.extra{
       Some(extra)=>(extra.options,extra.reservation),
       None=>(None,None),
      };
      match state.core.run_direct_fast(msg.handler,msg.arguments,options.as_deref(),slice,send_host,&mut burst){
      Ok(polled)=>{
       if matches!(&polled,Poll::Awaiting(_)|Poll::Yielded){state.core.attach_active_mailbox(reservation);}
       polled
      }
      Err(arguments)=>{
       let _=state.core.admit_direct_send(msg.handler,arguments,options.map(|options|*options),reservation);
       state.core.poll_with_send_burst(slice,send_host,&mut burst)
      }
     }},
     Some(host@Ingress::Host(_))=>{
      leaf_streak=0;
      popped_direct+=1;
      Self::enqueue_ingress(state,host);
      if state.core.pending()==0{continue;}
      state.core.poll_with_send_burst(slice,send_host,&mut burst)
     },
     None=>Poll::Idle,
    }
   }else{
    state.core.poll_with_send_burst(slice,send_host,&mut burst)
   };
   if let Some(ctx)=&send_ctx{let _=ctx.flush_staged();}
   let charge_turn=|remaining:u64, used:u64|remaining.saturating_sub(used.saturating_sub(fuel_before).max(1));
   if !matches!(polled,Poll::Idle|Poll::Awaiting(_)){
    burst_remaining=charge_turn(burst_remaining,state.core.statistics().fuel_used);
   }
   if matches!(polled,Poll::Finished{has_waiter:true,..}){notify_local=true;}
   if let Some(ctx)=&send_ctx{
    if ctx.created_resources.get(){state.owns_resources=true;}
   }
   if self.close_failed_turn(state){
    if let Some(ctx)=&send_ctx{
     let _=ctx.take_process_dict();
     let _=ctx.take_cached_table();
    }
    if popped_direct>0{
     let inbox_empty=unsafe{self.direct_inbox.is_empty_consumer()};
     unsafe{self.direct_inbox.note_popped_unbounded(popped_direct,inbox_empty);}
    }
    return (false,true,None);
   }
   state.core.apply_pending_upgrade();
   match polled{
    Poll::Awaiting(_)=>{
     if let Some(request)=state.core.take_request(){
      if let Some(ctx)=&send_ctx{
       if ctx.created_resources.get(){state.owns_resources=true;}
       if let Some(last)=ctx.take_last_ref(){state.last_direct_ref=Some(last);}
       state.process_dict=ctx.take_process_dict();
      }
      let pending_call=send_ctx.as_ref().and_then(|ctx|ctx.pending_inline_call.take());
      let registration=self.register(state,request,pending_call);
      // An immediate reply can also charge for loading its continuation.
      burst_remaining=charge_turn(burst_remaining,state.core.statistics().fuel_used);
      if let Err(fault)=registration{
       state.core.abort_current(fault);
       if self.close_failed_turn(state){return (false,true,None);}
      }else if state.wait.is_none()&&state.direct_receive.is_none()&&state.direct_tcp_read.is_none(){
       // Synchronous fast-path effect (std_table / std_atomic / direct send / direct request)
       // resumed immediately without parking — continue executing in this slice!
       if let Some(ctx)=&send_ctx{
        ctx.put_last_ref(state.last_direct_ref.take());
        ctx.put_process_dict(state.process_dict.take());
       }
       continue;
      }
     }else{
      if let Some(ctx)=&send_ctx{
       if let Some(pending)=ctx.pending_direct_tcp_read.borrow_mut().take(){
        self.mark_used_io();
        state.direct_tcp_read=Some(Box::new(pending));
        if ctx.created_resources.get(){state.owns_resources=true;}
        if let Some(last)=ctx.take_last_ref(){state.last_direct_ref=Some(last);}
        state.process_dict=ctx.take_process_dict();
        break;
       }
       if ctx.created_resources.get(){state.owns_resources=true;}
       if let Some(last)=ctx.take_last_ref(){state.last_direct_ref=Some(last);}
       state.process_dict=ctx.take_process_dict();
      }
      if popped_direct>0{
       let inbox_empty=unsafe{self.direct_inbox.is_empty_consumer()};
       unsafe{self.direct_inbox.note_popped_unbounded(popped_direct,inbox_empty);}
      }
      state.core.put_cached_burst(burst);state.core.flush_hot_state();
      return (true,notify_local,None);
     }
     break;
    }
    Poll::Idle|Poll::Finished{..} if state.stopping=>{
     if let Some(ctx)=&send_ctx{
      if ctx.created_resources.get(){state.owns_resources=true;}
      let _=ctx.take_process_dict();
     }
     self.close_locked(state);return (false,true,None);
    },
    Poll::Finished{..}=>{
     if state.wait.is_some()||state.direct_receive.is_some()||state.direct_tcp_read.is_some(){break;}
     // The next poll already attempts to take an inbox message. Only the
     // end-of-burst recheck needs to observe the producer's head.
    },
    Poll::Idle=>break,
    Poll::Yielded=>break,
   }
  }
  if let Some(ctx)=&send_ctx{
   if ctx.created_resources.get(){state.owns_resources=true;}
   if let Some(last)=ctx.take_last_ref(){state.last_direct_ref=Some(last);}
   if state.process_dict.is_none(){state.process_dict=ctx.take_process_dict();}
   if let Some(slot)=ctx.take_cached_table(){state.cached_table=Some(slot);}
   if let Some((h,dt))=ctx.take_direct_tcp(){if !dt.is_closed(){state.cached_direct_tcp=Some((h,dt));}}
   ctx.drain_new_direct_sockets(state);
   if let Some(oc)=ctx.take_op_cache(){state.op_cache=Some(oc);}
  }
  state.core.put_cached_burst(burst);
  let inbox_empty=unsafe{self.direct_inbox.is_empty_consumer()};
  if popped_direct>0||inbox_empty{unsafe{self.direct_inbox.note_popped_unbounded(popped_direct,inbox_empty);}}
  let again=state.wait.is_none()&&state.direct_receive.is_none()&&state.direct_tcp_read.is_none()&&(state.core.pending()>0||!inbox_empty);
  state.core.finish_scheduled_hot_state(again);
  if self.close_failed_turn(state){return (false,true,None);}
  let mut handoff=None;
  if !again{
   // Release table handle pin when transitioning to idle so closed tables are
   // reclaimed promptly; in-burst table ops still hit InlineSendCtx::cached_table.
   state.cached_table=None;
   state.scheduled=false;
   self.scheduled_atomic.swap(false,Ordering::SeqCst);
   // Double-check against a concurrent producer whose RMW published a
   // message or reply before the token was cleared.
   let direct_ready=(state.direct_tcp_read.is_some()&&self.direct_read_ready.load(Ordering::SeqCst)!=DIRECT_READ_WAIT)||state.direct_receive.as_ref().is_some_and(|w|self.direct_refs.get().is_some_and(|r|lock(r).entries.get(&w.reference).is_some_and(|e|e.result.is_some())));
   if ((state.wait.is_none()&&state.direct_receive.is_none()&&state.direct_tcp_read.is_none()&&!unsafe{self.direct_inbox.is_empty_consumer()})||direct_ready||self.cancel_pending.load(Ordering::Acquire))
    &&self.scheduled_atomic.compare_exchange(false,true,Ordering::AcqRel,Ordering::Acquire).is_ok(){
    state.scheduled=true;
    return (true,notify_local,None);
   }
   if allow_handoff{
    if let Some(ctx)=&send_ctx{
     let _=ctx.flush_staged();
     handoff=ctx.take_handoff();
    }
   }
  }
  (again,notify_local,handoff)
 }
}
impl Runnable for ScheduledActor{
 fn run(&self,budget:usize)->bool{
  let _sched_guard=celc_mir::atom::enter_scheduler_count(self.env.scheduler.worker_count());
  const MAX_TAIL_HANDOFF_HOPS_IDLE:usize=128;
  const MAX_TAIL_HANDOFF_HOPS_BUSY:usize=8;
  let cached_owner=self.owner.upgrade();
  let mut current:Option<Arc<ScheduledActor>>=None;
  let mut pending_u64:Option<(u32,u64)>=None;
  let mut hops=0usize;
  let mut fast_gate=None;
  loop{
   let actor:&ScheduledActor=match current.as_ref(){
    Some(a)=>a,
    None=>self,
   };
   let max_hops=if actor.env.scheduler.has_ready_backlog(){MAX_TAIL_HANDOFF_HOPS_BUSY}else{MAX_TAIL_HANDOFF_HOPS_IDLE};
   let allow_handoff=hops<max_hops
    &&!actor.env.scheduler.is_stopped()
    &&!actor.env.gate.pause.load(Ordering::Acquire);
   if let Some((handler,value))=pending_u64.take(){
    if fast_gate.is_none(){fast_gate=self.env.gate.try_fast_ticket();}
    if fast_gate.is_some(){
     let fast_res=std::panic::catch_unwind(std::panic::AssertUnwindSafe(||{
      let mut state=lock(&actor.state);
      match actor.try_drive_direct_u64_handoff(&mut state,handler,value,budget,allow_handoff,cached_owner.as_ref()){
       Ok((again,next_handoff))=>(again,false,next_handoff),
       Err(())=>{
        if !state.closed
         && actor.direct_inbox.push(Ingress::SendU64{handler,value}).is_ok()
        {
         actor.env.trace.record(actor.id,"send",Some(handler));
        }
        actor.env.trace.record(actor.id,"schedule",None);
        actor.drive_with_turn_limit_handoff(&mut state,budget,512,allow_handoff,cached_owner.as_ref())
       }
      }
     }));
     match fast_res{
      Ok((again,notify_local,next_handoff))=>{
       if notify_local{actor.wake_local();}
       if again{
        if let Some(next)=next_handoff{next.enqueue_or_drop();}
        if let Some(cur)=current{
         if !cur.env.scheduler.enqueue(Arc::clone(&cur) as Arc<dyn Runnable>){
          cur.scheduled_atomic.store(false,Ordering::Release);
         }
         return false;
        }
        return true;
       }
       if let Some(next)=next_handoff{
        let max_hops=if next.target.env.scheduler.has_ready_backlog(){MAX_TAIL_HANDOFF_HOPS_BUSY}else{MAX_TAIL_HANDOFF_HOPS_IDLE};
        if hops<max_hops
         &&!next.target.env.scheduler.is_stopped()
         &&!next.target.env.gate.pause.load(Ordering::Acquire)
        {
         current=Some(next.target);
         pending_u64=next.direct_u64;
         hops+=1;
         continue;
        }
        next.enqueue_or_drop();
       }
       return false;
      }
      Err(payload)=>{
       {
        let mut state=lock(&actor.state);
        state.scheduled=false;
        actor.scheduled_atomic.store(false,Ordering::SeqCst);
        actor.close_locked(&mut state);
       }
       actor.wake_local();
       std::panic::resume_unwind(payload);
      }
     }
    }else if !actor.closed_atomic.load(Ordering::Acquire)
     && actor.direct_inbox.push(Ingress::SendU64{handler,value}).is_ok()
    {
     actor.env.trace.record(actor.id,"send",Some(handler));
    }
   }
   actor.env.trace.record(actor.id,"schedule",None);
   match std::panic::catch_unwind(std::panic::AssertUnwindSafe(||{
    actor.drive_with_turn_limit_handoff(&mut lock(&actor.state),budget,512,allow_handoff,cached_owner.as_ref())
   })){
    Ok((again,notify_local,next_handoff))=>{
     if notify_local{actor.wake_local();}
     if again{
      if let Some(next)=next_handoff{next.enqueue_or_drop();}
      if let Some(cur)=current{
       if !cur.env.scheduler.enqueue(Arc::clone(&cur) as Arc<dyn Runnable>){
        cur.scheduled_atomic.store(false,Ordering::Release);
       }
       return false;
      }
      return true;
     }
     if let Some(next)=next_handoff{
      let max_hops=if next.target.env.scheduler.has_ready_backlog(){MAX_TAIL_HANDOFF_HOPS_BUSY}else{MAX_TAIL_HANDOFF_HOPS_IDLE};
      if hops<max_hops
       &&!next.target.env.scheduler.is_stopped()
       &&!next.target.env.gate.pause.load(Ordering::Acquire)
      {
       current=Some(next.target);
       pending_u64=next.direct_u64;
       hops+=1;
       continue;
      }
      next.enqueue_or_drop();
     }
     return false;
    }
    Err(payload)=>{
     {
      let mut state=lock(&actor.state);
      state.scheduled=false;
      actor.scheduled_atomic.store(false,Ordering::SeqCst);
      actor.close_locked(&mut state);
     }
     actor.wake_local();
     std::panic::resume_unwind(payload);
    }
   }
  }
 }
}
impl Drop for ScheduledActor{
 fn drop(&mut self){
  self.close_locked(&mut lock(&self.state));
  if !self.published_to_directory.load(Ordering::Acquire){
   if let Some(owner)=self.owner.upgrade(){
    owner.directory.retire_unused(self.id);
   }
  }
 }
}

/// One host-owned effect intent; request data is borrowed to keep the
/// completion shape and correlation immutable across external execution.
pub struct Effect{request:AwaitRequest,partial_write:Option<cel_net::sockets::PartialWrite>,waits:Arc<WaitRegistry>,ticket:WaitTicket,id:u128,submitted:bool,options:Options,owner:Weak<ScheduledActor>,scope:Weak<AtomicBool>,created:Instant,cached_deadline:Option<Instant>,operation_deadline:Option<Instant>}
impl LocalReply{
 pub(crate) fn from_wire(value:&WireValue,shape:Option<&ValueShape>)->Option<Self>{
  match(shape,value){
   (None,WireValue::Null)=>Some(Self::Unit),
   (Some(ValueShape::I64),WireValue::I64(n))=>Some(Self::I64(*n)),
   (Some(ValueShape::U64),WireValue::U64(n))=>Some(Self::U64(*n)),
   (Some(ValueShape::Bool),WireValue::Bool(b))=>Some(Self::Bool(*b)),
   _=>None,
  }
 }
 fn into_value(self,shape:Option<&ValueShape>)->Result<Option<Value>,Fault>{
  match(self,shape){
   (Self::Unit,None)=>Ok(None),
   (Self::I64(n),Some(ValueShape::I64))=>Ok(Some(Value::I64(n))),
   (Self::U64(n),Some(ValueShape::U64))=>Ok(Some(Value::U64(n))),
   (Self::Bool(b),Some(ValueShape::Bool))=>Ok(Some(Value::Bool(b))),
   _=>Err(invalid("local Actor reply type mismatch")),
  }
 }
}
impl Effect{
 pub(crate) fn take_partial_write(&mut self)->Option<cel_net::sockets::PartialWrite>{self.partial_write.take()}
 pub(crate) fn task_scope(&self)->Weak<AtomicBool>{self.scope.clone()}
 pub(crate) fn actor_id(&self)->Option<u64>{self.owner.upgrade().map(|actor|actor.id())}
 pub(crate) fn io_deadline(&mut self)->Result<Instant,Fault>{
  if let Some(at)=self.operation_deadline{return Ok(at);}
  let Some(base)=celc_async_mir::builtins::timeout_base(&self.request.callee).map(str::to_owned)else{let at=self.deadline().unwrap_or(self.created);self.operation_deadline=Some(at);return Ok(at);};
  let Some(Value::U64(milliseconds))=self.request.arguments.pop()else{return Err(invalid("operation timeout requires milliseconds"));};
  let at=self.created.checked_add(Duration::from_millis(milliseconds)).ok_or_else(||invalid("operation timeout overflow"))?;
  self.request.callee=base;let at=self.deadline().map_or(at,|deadline|at.min(deadline));self.operation_deadline=Some(at);Ok(at)
 }
 pub(crate) fn unbounded_service_accept(&self)->bool{
  self.deadline().is_none()&&(self.request.callee=="std::fs_watch::recv"||(self.request.callee==celc_async_mir::builtins::TCP_ACCEPT_SHUTDOWN&&self.options.shared.as_ref().is_some_and(|budget|budget.is_control())))
 }
 pub(crate) fn submission_started(&self)->bool{self.submitted}
 pub(crate) fn transfer_request(&mut self,socket:u64){self.request.callee=crate::std_io::TRANSFER.into();self.request.arguments=vec![Value::U64(socket)];}
 pub(crate) fn adopt_request(&mut self){self.request.callee=crate::std_io::ADOPT.into();self.request.arguments.clear();}
 pub fn request(&self)->&AwaitRequest{&self.request}
 pub(crate) fn socket_owner(&self)->Weak<ScheduledActor>{self.owner.clone()}
 pub fn begin_submission(&mut self)->bool{
  if self.submitted{return false;}
  self.submitted=self.waits.begin_rpc_effect_submission(self.ticket,self.id);self.submitted
 }
 pub(crate) fn is_pending(&self)->bool{self.waits.is_pending(self.ticket)}
 pub(crate) fn deadline(&self)->Option<Instant>{self.cached_deadline}
 pub(crate) fn execution_options(&self)->Options{self.options.clone()}
 pub(crate) fn take_arguments(&mut self)->Vec<Value>{std::mem::take(&mut self.request.arguments)}
 pub(crate) fn cancel_wait(&self){let _=self.waits.cancel_or_expire(self.ticket);}
 pub(crate) fn fail(self,fault:Fault){let _=self.waits.fail_rpc(self.ticket,self.id,fault);}
 #[allow(clippy::result_large_err)]
 pub(crate) fn scalar_result(self,reply:LocalReply)->Result<Reply,(Fault,Self)>{
  if !self.submitted{return Err((invalid("effect has not begun submission"),self));}
  if let Err(fault)=reply.into_value(self.request.result_shape.as_deref()){return Err((fault,self));}
  Ok(self.reply(WaitEvent::LocalReply(reply)))
 }
 #[allow(clippy::result_large_err)]
 pub(crate) fn packet4_result(self,reply:Packet4Reply)->Result<Reply,(Fault,Self)>{
  if !self.submitted{return Err((invalid("effect has not begun submission"),self));}
  let Some(ValueShape::Result(ok,error))=self.request.result_shape.as_deref()else{
   return Err((invalid("Packet4 completion requires a Result"),self));
  };
  let matches=match (&reply,ok.as_ref()){
   (Packet4Reply::Written(_),ValueShape::U64)=>true,
   (Packet4Reply::Bytes(_)|Packet4Reply::SharedBytes(_),ValueShape::Binary)=>true,
   (Packet4Reply::ByteVec(_),ValueShape::Vector(element))=>element.as_ref()==&ValueShape::Binary,
   (Packet4Reply::Bool(_),ValueShape::Bool)=>true,
   (Packet4Reply::Text(_),ValueShape::HeapText)=>true,
   (Packet4Reply::Frames(_),ValueShape::Option(value))=>
    matches!(value.as_ref(),ValueShape::Vector(element) if element.as_ref()==&ValueShape::Binary),
   _=>false,
  };
  if !matches||error.as_ref()!=&ValueShape::HeapText{return Err((invalid("Packet4 reply type mismatch"),self));}
  Ok(self.reply(WaitEvent::Packet4(reply)))
 }
 fn reply(&self,event:WaitEvent)->Reply{
  Reply{waits:Arc::clone(&self.waits),ticket:self.ticket,id:self.id,event}
 }
 /// Encode once after submission. Validation errors preserve both the
 /// effect receipt and result. Encoded replies can retry admission without
 /// repeating the external operation. Unit replies have an empty carrier.
 #[allow(clippy::result_large_err)] // Preserve the effect and caller-owned reply for retry.
 pub fn encode_result(self,reply:Option<Value>)->Result<Reply,(Fault,Self,Option<Value>)>{
  if !self.submitted{return Err((invalid("effect has not begun submission"),self,reply));}
  let encoded=match (self.request.result_shape.as_deref(),&reply){
   (Some(shape),Some(value))=>value_wire::encode(shape,value).map_err(|error|invalid(error.0)),
   (None,None)=>Ok(Vec::new()),_=>Err(invalid("effect reply type mismatch")),
  };
  match encoded{
   Ok(bytes)=>Ok(self.reply(WaitEvent::Rpc(bytes))),
   Err(error)=>Err((error,self,reply)),
  }
 }
 /// Encode a claimed mailbox value without copying or consuming its payload.
 /// The caller retains the claim until try_deliver accepts this exact wait.
 #[allow(clippy::result_large_err)] // Preserve the effect for retry without boxing on failure.
 pub(crate) fn encode_borrowed_result(self,reply:&Value)->Result<Reply,(Fault,Self)>{
  if !self.submitted{return Err((invalid("effect has not begun submission"),self));}
  let encoded=self.request.result_shape.as_deref().ok_or_else(||invalid("receive needs a value result"))
   .and_then(|shape|value_wire::encode(shape,reply).map_err(|error|invalid(error.0)));
  match encoded{
   Ok(bytes)=>Ok(self.reply(WaitEvent::Rpc(bytes))),
   Err(fault)=>Err((fault,self)),
  }
 }
}
impl Packet4Reply{
 fn into_value(self)->Value{
  let payload=match self{
   Self::Written(count)=>Value::U64(count),
   Self::Bytes(bytes)=>Value::bytes(bytes),
   Self::SharedBytes(bytes)=>Value::Bytes(bytes),
   Self::ByteVec(items)=>{
    let capacity=items.len();
    let elements=items.into_iter().map(Value::Bytes).collect();
    Value::Vector{elements,capacity}
   },
   Self::Bool(flag)=>Value::Bool(flag),
   Self::Text(text)=>Value::Text(text),
   Self::Frames(None)=>Value::None,
   Self::Frames(Some(frames))=>{
    let capacity=frames.len();
    let elements=frames.into_iter().map(Value::bytes).collect();
    Value::Some(Box::new(Value::Vector{elements,capacity}))
   },
  };
  Value::Ok(Box::new(payload))
 }
}
impl Drop for Effect{fn drop(&mut self){if !self.submitted{self.waits.cancel_unsubmitted_rpc_effect(self.ticket,self.id);}}}
pub struct Reply{waits:Arc<WaitRegistry>,ticket:WaitTicket,id:u128,event:WaitEvent}
impl Reply{
 pub(crate) fn is_pending(&self)->bool{self.waits.is_pending(self.ticket)}
 pub(crate) fn cancel_wait(&self){let _=self.waits.cancel_or_expire(self.ticket);}
 pub fn try_deliver(self)->Result<Wake,(WaitError,Self)>{
  let Self{waits,ticket,id,event}=self;
  waits.complete_rpc_event(Some(ticket),id,event)
   .map_err(|(error,event)|(error,Self{waits,ticket,id,event}))
 }
}

#[cfg(test)]
mod direct_cancel_tests{
 use super::*;

 #[test]
 fn direct_sends_keep_waking_a_draining_actor(){
  let source="actor Counter{state{total:u64=0} Add(n:u64) -> state.total+=n.}";
  let ast=celc_actor::local_actor::prepare(&celc_parser::parse(source).unwrap()).unwrap();
  let catalog=Arc::new(crate::local_actor::Catalog::compile(&ast,Arc::new(CodeImage::new(1,[0;32],1,()))).unwrap());
  let mut vm=Vm::new(3,16).unwrap();
  let service=Service::attach_local(&vm,Config::default(),catalog.clone(),0,None).unwrap();
  let plan=catalog.plans()["Counter"].clone();
  let handler=plan.contract().handlers[0].id;
  let field=plan.contract().state[0].id;
  let actor=service.spawn(plan,catalog.image(),0).unwrap();
  const PER_SENDER:u64=2_048;
  std::thread::scope(|scope|for _ in 0..4{
   scope.spawn(||for i in 0..PER_SENDER{
    actor.try_send_direct(handler,crate::owned_async::DirectArgs::One(Value::U64(1)),None).unwrap();
    if i%8==0{std::thread::yield_now();}
   });
  });
  let deadline=Instant::now()+Duration::from_secs(3);
  loop{
   let (_,WireValue::Record(fields))=actor.snapshot() else{panic!("counter state is not a record");};
   if fields.get(&field)==Some(&WireValue::U64(PER_SENDER*4)){break;}
   assert!(Instant::now()<deadline,"last direct send did not wake its actor");
   std::thread::yield_now();
  }
  service.shutdown();vm.shutdown();
 }

 #[test]
 fn direct_cancel_retires_parked_turn_and_queued_call_without_target_lock(){
  let source="actor Worker{Hold():u64 -> std::process::wait_shutdown(), return 1. Work(n:u64):u64 -> return n.}";
  let ast=celc_actor::local_actor::prepare(&celc_parser::parse(source).unwrap()).unwrap();
  let catalog=Arc::new(crate::local_actor::Catalog::compile(&ast,Arc::new(CodeImage::new(1,[0;32],1,()))).unwrap());
  let mut vm=Vm::new(1,32).unwrap();
  let service=Service::attach_local(&vm,Config{max_actors:8,..Default::default()},catalog.clone(),8,None).unwrap();
  let actor=service.spawn(catalog.plans()["Worker"].clone(),catalog.image(),8).unwrap();
  let hold=catalog.plans()["Worker"].contract().handlers.iter().find(|h|h.name=="Hold").unwrap().id;
  let work=catalog.plans()["Worker"].contract().handlers.iter().find(|h|h.name=="Work").unwrap().id;
  let entry=|handler,flag:&Arc<AtomicBool>|DirectRefEntry{actor_type:actor.actor_type,handler,result:None,reply_bytes:0,waiting:false,cancel:flag.clone(),target:Arc::downgrade(&actor)};
  let hold_flag=Arc::new(AtomicBool::new(false));
  let (held_tx,held_rx)=mpsc::channel();
  {
   let mut state=lock(&actor.state);
   state.core.try_call_callback(hold,vec![],Options{cancel:Some(hold_flag.clone()),..Default::default()},move |res|{let _=held_tx.send(res);}).unwrap();
   actor.schedule(&mut state);
  }
  let until=Instant::now()+Duration::from_secs(2);
  let ticket=loop{
   if let Some(ticket)=lock(&actor.state).wait.as_ref().map(|w|w.ticket){break ticket;}
   assert!(Instant::now()<until,"handler did not park");
   std::thread::sleep(Duration::from_millis(1));
  };
  let queued_flag=Arc::new(AtomicBool::new(false));
  let (cancel_tx,cancel_rx)=mpsc::channel();
  let (next_tx,next_rx)=mpsc::channel();
  {
   let mut state=lock(&actor.state);
   state.core.try_call_callback(work,vec![Value::U64(5)],Options{cancel:Some(queued_flag.clone()),..Default::default()},move |res|{let _=cancel_tx.send(res);}).unwrap();
   state.core.try_call_callback(work,vec![Value::U64(7)],Options::default(),move |res|{let _=next_tx.send(res);}).unwrap();
   // Deliberately keep the target lock: notification must not acquire it.
   entry(work,&queued_flag).cancel();
  }
  assert!(matches!(cancel_rx.recv_timeout(Duration::from_secs(2)).unwrap(),Err(Fault::Cancelled)));
  assert!(matches!(held_rx.try_recv(),Err(mpsc::TryRecvError::Empty)));
  assert!(matches!(next_rx.try_recv(),Err(mpsc::TryRecvError::Empty)));
  // Callbacks can deliver before the reservation is dropped. Synchronize
  // with the worker's state lock before inspecting mailbox accounting.
  {
   let state=lock(&actor.state);
   assert_eq!(state.core.pending(),2);
   assert_eq!(actor.pending(),2);
   assert!(actor.env.waits.is_pending(ticket));
  }
  {
   let _state=lock(&actor.state);
   entry(hold,&hold_flag).cancel();
  }
  assert!(matches!(held_rx.recv_timeout(Duration::from_secs(2)).unwrap(),Err(Fault::Cancelled)));
  assert!(matches!(next_rx.recv_timeout(Duration::from_secs(2)).unwrap(),Ok(Some(Value::U64(7)))));
  {
   let state=lock(&actor.state);
   assert_eq!(state.core.pending(),0);
   assert!(!actor.env.waits.is_pending(ticket));
   assert_eq!(actor.pending(),0);
  }
  service.shutdown();vm.shutdown();
 }
}

#[cfg(test)]
mod request_payload_tests{
 use super::*;
 use crate::owned_async::DirectArgs;

 #[test]
 fn local_request_payload_transfers_and_restores_without_losing_receiver(){
  for values in [vec![],vec![Value::U64(7)],vec![Value::U64(8),Value::U64(9)]]{
   let mut direct=DirectArgs::from_vec(values.clone());
   {
    let mut payload=LocalRequestPayload::Inline(&mut direct);
    assert_eq!(payload.values(),values.as_slice());
    let owned=payload.take();
    assert!(payload.values().is_empty());
    payload.restore(owned);
    assert_eq!(payload.values(),values.as_slice());
   }
   let receiver=Value::Record(vec![Value::U64(1),Value::U64(2)]);
   let mut effect=vec![receiver.clone()];
   effect.extend(values.clone());
   {
    let mut payload=LocalRequestPayload::Effect(&mut effect);
    assert_eq!(payload.values(),values.as_slice());
    let owned=payload.take();
    assert!(payload.values().is_empty());
    payload.restore(owned);
    assert_eq!(payload.values(),values.as_slice());
   }
   assert_eq!(effect[0],receiver);
   assert_eq!(&effect[1..],values.as_slice());
  }
 }
}

#[cfg(test)]
mod direct_ref_budget_and_slot_tests{
 use super::*;

 #[test]
 fn direct_ref_box_enforces_reply_byte_budget_and_reclaims_on_remove(){
  let mut rbox=DirectRefBox::default();
  let r1=cel_mailbox::Reference::fresh().unwrap();
  let r2=cel_mailbox::Reference::fresh().unwrap();
  let r3=cel_mailbox::Reference::fresh().unwrap();
  rbox.entries.insert(r1,DirectRefEntry{
   actor_type:1,handler:0,result:None,reply_bytes:0,waiting:true,
   cancel:Arc::new(AtomicBool::new(false)),target:Weak::new(),
  });
  let big=Value::Bytes(vec![0u8;5*1024*1024].into());
  assert!(rbox.store_reply(&r1,Ok(Some(big)),Instant::now(),0));
  assert!(rbox.reply_bytes>=5*1024*1024);

  // Second 5 MiB reply succeeds without artificial 8 MiB direct-ref cap.
  rbox.entries.insert(r2,DirectRefEntry{
   actor_type:1,handler:0,result:None,reply_bytes:0,waiting:false,
   cancel:Arc::new(AtomicBool::new(false)),target:Weak::new(),
  });
  let big2=Value::Bytes(vec![1u8;5*1024*1024].into());
  assert!(!rbox.store_reply(&r2,Ok(Some(big2)),Instant::now(),0));
  assert!(rbox.entries.get(&r2).unwrap().result.as_ref().unwrap().0.is_ok());
  assert!(rbox.reply_bytes>=10*1024*1024);

  // Spilling another 4 MiB completed ref also succeeds and tracks bytes accurately.
  let big3_bytes=direct_reply_bytes(&Ok(Some(Value::Bytes(vec![2u8;4*1024*1024].into()))));
  rbox.insert_completed(CompletedDirectRef{
   reference:r3,actor_type:1,handler:0,
   result:Ok(Some(Value::Bytes(vec![2u8;4*1024*1024].into()))),
   reply_bytes:big3_bytes,arrived:Some(Instant::now()),
  });

  // Removing r1 reclaims its bytes, and drain_all reclaims the remaining two entries.
  let before_remove=rbox.reply_bytes;
  assert!(rbox.remove_entry(&r1).is_some());
  assert!(rbox.reply_bytes<before_remove);
  let drained=rbox.drain_all();
  assert_eq!(drained.len(),2);
  assert!(rbox.entries.is_empty());
  assert_eq!(rbox.reply_bytes,0);
  // Exceeding the adaptive backpressure cap stores MemoryExceeded with 0 bytes and wakes waiter.
  let max_bytes=crate::hw_limits::direct_ref_max_bytes();
  let r_big=cel_mailbox::Reference::fresh().unwrap();
  rbox.entries.insert(r_big,DirectRefEntry{
   actor_type:1,handler:0,result:None,reply_bytes:0,waiting:true,
   cancel:Arc::new(AtomicBool::new(false)),target:Weak::new(),
  });
  let payload=Value::Bytes(vec![0u8;64].into());
  assert!(rbox.store_reply(&r_big,Ok(Some(payload)),Instant::now(),max_bytes));
  assert_eq!(rbox.reply_bytes,0);
  assert!(matches!(rbox.entries.get(&r_big).unwrap().result.as_ref().unwrap().0,Err(Fault::MemoryExceeded)));
 }

 #[test]
 fn parkable_wait_rejects_raw_io_and_business_io(){
  assert!(is_parkable_wait(WaitSource::Rpc(1),false));
  assert!(is_parkable_wait(WaitSource::Timer(1),false));
  assert!(!is_parkable_wait(WaitSource::Rpc(1),true));
  assert!(!is_parkable_wait(WaitSource::Io(cel_io::OpToken{slot:0,generation:1}),false));
 }
}

#[cfg(test)]
mod concurrent_request_tests {
 use super::*;
 use crate::local_actor::Catalog;

 #[test]
 fn concurrent_senders_receive_their_own_replies_in_mailbox_order() {
  const SENDERS: usize = 16;
  const CALLS: usize = 128;
  const STRIDE: u64 = (SENDERS * CALLS) as u64;
  let source = "actor Counter { state { n:u64=0 } Add(tag:u64):u64 -> state.n+=1, return state.n*2048+tag . }";
  let ast = celc_actor::local_actor::prepare(&celc_parser::parse(source).unwrap()).unwrap();
  let image = Arc::new(CodeImage::new(1,[1;32],1,()));
  let catalog = Arc::new(Catalog::compile(&ast,Arc::clone(&image)).unwrap());
  let mut vm = Vm::new(4,32).unwrap();
  let service = Service::attach_local(&vm,Config::default(),Arc::clone(&catalog),0,None).unwrap();
  let actor = service.spawn(Arc::clone(&catalog.plans()["Counter"]),image,SENDERS*CALLS).unwrap();
  let start = std::sync::Barrier::new(SENDERS);
  let mut serials = std::thread::scope(|scope| {
   let threads: Vec<_> = (0..SENDERS).map(|sender| {
    let actor = &actor;
    let start = &start;
    scope.spawn(move || {
     start.wait();
     let calls: Vec<_> = (0..CALLS).map(|i| {
      let tag = (sender*CALLS+i) as u64;
      (tag,actor.try_call(1,vec![Value::U64(tag)]).unwrap())
     }).collect();
     let mut seen = Vec::with_capacity(CALLS);
     for (tag, call) in calls {
      let WireValue::U64(reply) = call.receiver().recv_timeout(Duration::from_secs(5)).unwrap().unwrap() else { panic!("wrong reply type"); };
      assert_eq!(reply % STRIDE,tag);
      seen.push(reply / STRIDE);
     }
     assert!(seen.windows(2).all(|pair|pair[0]<pair[1]));
     seen
    })
   }).collect();
   threads.into_iter().flat_map(|thread|thread.join().unwrap()).collect::<Vec<_>>()
  });
  serials.sort_unstable();
  assert!(serials.into_iter().eq(1..=STRIDE));
  service.shutdown();
  vm.shutdown();
 }

 #[test]
 fn direct_ref_box_enforces_quota_releases_on_remove_and_drain_all(){
  let mut box_=DirectRefBox::default();
  let r1=cel_mailbox::Reference::from_parts([1,1,1]).unwrap();
  let r2=cel_mailbox::Reference::from_parts([1,1,2]).unwrap();
  let make_entry=||DirectRefEntry{
   actor_type:1,handler:0,result:None,reply_bytes:0,waiting:true,
   cancel:Arc::new(AtomicBool::new(false)),target:Weak::new(),
  };
  box_.entries.insert(r1,make_entry());
  box_.entries.insert(r2,make_entry());
  let max_bytes=crate::hw_limits::direct_ref_max_bytes();
  // Store a 1 MiB reply into r1 -> fits under adaptive direct_ref_max_bytes().
  const CHUNK:usize=1024*1024;
  let big1=Value::Bytes(celc_mir::sum_layout::SharedBytes::from_vec(vec![0u8;CHUNK]));
  assert!(box_.store_reply(&r1,Ok(Some(big1)),Instant::now(),0));
  let b1=box_.reply_bytes;
  assert!(b1>=CHUNK&&b1<=max_bytes);
  // With `inline_reserve = max_bytes - b1`, a second 1 MiB reply into r2 exceeds `max_bytes`
  // while r1 is live -> Fault::MemoryExceeded & 0 bytes.
  let inline_reserve=max_bytes.saturating_sub(b1);
  let big2=Value::Bytes(celc_mir::sum_layout::SharedBytes::from_vec(vec![0u8;CHUNK]));
  assert!(box_.store_reply(&r2,Ok(Some(big2)),Instant::now(),inline_reserve));
  assert!(matches!(box_.entries.get(&r2).and_then(|e|e.result.as_ref()),Some((Err(Fault::MemoryExceeded),_))));
  assert_eq!(box_.entries.get(&r2).unwrap().reply_bytes,0);
  // Removing r1 releases its quota so r2 can now fit under the same inline_reserve.
  assert!(box_.remove_entry(&r1).is_some());
  assert_eq!(box_.reply_bytes,0);
  let big3=Value::Bytes(celc_mir::sum_layout::SharedBytes::from_vec(vec![0u8;CHUNK]));
  assert!(box_.store_reply(&r2,Ok(Some(big3)),Instant::now(),inline_reserve));
  assert_eq!(box_.reply_bytes,b1);
  // drain_all clears entries and resets reply_bytes to 0.
  let drained=box_.drain_all();
  assert_eq!(drained.len(),1);
  assert_eq!(box_.reply_bytes,0);
  assert!(box_.entries.is_empty());
 }

 #[test]
 fn scoped_registry_tracks_parents_and_reap_cursor_wraps_cleanly(){
  let source = "actor Worker { state { n:u64=0 } Ping():u64 -> return state.n . }";
  let ast = celc_actor::local_actor::prepare(&celc_parser::parse(source).unwrap()).unwrap();
  let image = Arc::new(CodeImage::new(1,[2;32],1,()));
  let catalog = Arc::new(Catalog::compile(&ast,Arc::clone(&image)).unwrap());
  let plan = Arc::clone(&catalog.plans()["Worker"]);
  let mut vm = Vm::new(2,16).unwrap();
  let service = Service::attach_local(&vm,Config::default(),Arc::clone(&catalog),0,None).unwrap();

  let parent1 = service.spawn(Arc::clone(&plan),Arc::clone(&image),8).unwrap();
  let parent2 = service.spawn(Arc::clone(&plan),Arc::clone(&image),8).unwrap();
  let live_scope = Arc::new(AtomicBool::new(true));
  let dead_scope = Arc::new(AtomicBool::new(true));

  // Spawn 40 scoped children under parent1 and 160 under parent2 (> SCOPED_REAP_BUDGET = 128).
  let mut p1_children = Vec::new();
  for _ in 0..40 {
   p1_children.push(service.owner.spawn_scoped(parent1.id,Arc::downgrade(&live_scope),Arc::clone(&plan),Arc::clone(&image),4).unwrap());
  }
  let mut p2_live = Vec::new();
  let mut p2_dead = Vec::new();
  for i in 0..160 {
   if i % 5 == 0 {
    p2_dead.push(service.owner.spawn_scoped(parent2.id,Arc::downgrade(&dead_scope),Arc::clone(&plan),Arc::clone(&image),4).unwrap());
   } else {
    p2_live.push(service.owner.spawn_scoped(parent2.id,Arc::downgrade(&live_scope),Arc::clone(&plan),Arc::clone(&image),4).unwrap());
   }
  }
  assert_eq!(service.owner.scoped_count.load(Ordering::Acquire), 200);

  // 1. Real retire_scoped_for_exited removes & stops all parent1 children immediately.
  service.owner.retire_scoped_for_exited(&[Arc::clone(&parent1)]);
  assert_eq!(service.owner.scoped_count.load(Ordering::Acquire), 160);
  for c in &p1_children {
   assert!(c.is_closed(), "child of exited parent1 must be closed");
  }
  assert!(p2_live.iter().all(|c| !c.is_closed()));

  // 2. Flip dead_scope to false and invoke real reap_scoped() across multiple passes.
  dead_scope.store(false, Ordering::Release);
  service.owner.reap_scoped();
  // First pass is bounded by SCOPED_REAP_BUDGET (128) out of 160 -> cursor must advance non-zero.
  let first_cursor = lock(&service.owner.scoped).scan_cursor;
  assert_ne!(first_cursor, 0, "first bounded reap_scoped pass should advance cursor");
  assert!(service.owner.scoped_count.load(Ordering::Acquire) > p2_live.len());

  // Second pass finishes the tail and wraps around, reaping every remaining dead child while keeping live ones intact.
  service.owner.reap_scoped();
  assert_eq!(service.owner.scoped_count.load(Ordering::Acquire), p2_live.len());
  assert!(p2_dead.iter().all(|c| c.is_closed()), "every dead-scope child must be closed after bounded passes");
  assert!(p2_live.iter().all(|c| !c.is_closed()), "live-scope children must remain open");
  for c in &p2_dead {
   assert!(c.is_closed(), "dead-scope child must be closed by reap_scoped");
  }
  for c in &p2_live {
   assert!(!c.is_closed(), "live-scope child must not be closed by reap_scoped");
  }

  service.shutdown();
  vm.shutdown();
 }
}
