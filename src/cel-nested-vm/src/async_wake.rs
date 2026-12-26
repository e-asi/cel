//! Scheduler-owned bridge between source-level async functions,
//! the verified PlanMachine, and the event-driven Actor wait registry.
//! A waiter consumes no worker thread. A reply resumes the exact Frame
//! instead of replaying source code before the await expression.
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool,Ordering};
use std::sync::{Arc,Mutex,MutexGuard,Weak};
use std::time::{Duration,Instant};
use cel_async_vm::{AwaitRequest,PlanMachine,RequestOutbox};
use cel_code_lifetime::CodeImage;
use cel_coro::{Event,Frame,ResumeError,Step};
use cel_scheduler::Runnable;
use celc_continuation::ContinuationPlan;
use cel_schema::{Value,encode,decode};
use crate::wait_registry::{
 WaitDelivery,WaitError,WaitEvent,WaitRegistry,WaitSource,WaitTicket,
};

fn lock<T>(m:&Mutex<T>)->MutexGuard<'_,T>{
 m.lock().unwrap_or_else(|e|e.into_inner())
}
const MAX_SLICE:u32=16_384;
const CHECKPOINT_ENVELOPE:u64=1;

/// Owned effect intent. The caller must submit it only once.
pub struct PendingEffect{
 pub request:AwaitRequest,
 /// Actor namespace in high 64 bits, per-instance request in low 64.
 pub correlation_id:u128,
 pub ticket:WaitTicket,
}
impl PendingEffect{
 /// The Host must successfully pass this gate immediately before its
 /// first transport submission. Repeated attempts and expired/cancelled
 /// tickets are rejected. A true result does NOT imply remote execution.
 pub fn begin_submission(&self,registry:&WaitRegistry)->bool{
  registry.begin_rpc_effect_submission(self.ticket,self.correlation_id)
 }
 /// Abandon an intent that has not yet entered transport submission.
 /// Returns false if another thread started submission or if the wait
 /// has already been completed, cancelled or removed.
 pub fn cancel_before_submission(&self,registry:&WaitRegistry)->bool{
  registry.cancel_unsubmitted_rpc_effect(self.ticket,self.correlation_id)
 }
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum AsyncWakeError{
 InvalidNamespace,InvalidTimeout,WrongCodeImage,
 Plan(String),Frame(ResumeError),
 Wait(WaitError),MissingRegistry,MissingRequest,RequestMismatch,
 UnexpectedEvent,Cancelled,Deadline,
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum AsyncOutcome{
 Complete(Vec<u8>),
 Failed(AsyncWakeError),
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
struct Awaiting{
 ticket:WaitTicket,request_id:u64,correlation_id:u128,
}
struct TaskState{
 started:bool,awaiting:Option<Awaiting>,
 effect:Option<PendingEffect>,finished:bool,
 result:Option<AsyncOutcome>,
}
/// An initial run uses the same scheduler as its later wakeups.
/// A suspended task holds its CodeImage pin but never occupies a worker.
pub struct AsyncWakeTask{
 frame:Frame,
 outbox:RequestOutbox,
 registry:Weak<WaitRegistry>,
 myself:Weak<AsyncWakeTask>,
 namespace:u64,
 await_timeout:Duration,
 state:Mutex<TaskState>,
 admitted:AtomicBool,
 cancel_requested:AtomicBool,
}
impl AsyncWakeTask{
 pub fn new(
  registry:&Arc<WaitRegistry>,code:Arc<CodeImage>,
  plan:Arc<ContinuationPlan>,instance:u32,
  parameters:Vec<Value>,namespace:u64,
  await_timeout:Duration,
 )->Result<Arc<Self>,AsyncWakeError>{
  if namespace==0{return Err(AsyncWakeError::InvalidNamespace);}
  if await_timeout.is_zero(){return Err(AsyncWakeError::InvalidTimeout);}
  let (machine,outbox)=PlanMachine::new(plan,instance,parameters)
   .map_err(AsyncWakeError::Plan)?;
  let frame=Frame::new(code,machine);
  Ok(Arc::new_cyclic(|weak|Self{
   frame,outbox,registry:Arc::downgrade(registry),
   myself:weak.clone(),namespace,await_timeout,
   state:Mutex::new(TaskState{
    started:false,awaiting:None,effect:None,
    finished:false,result:None,
   }),
   admitted:AtomicBool::new(false),
   cancel_requested:AtomicBool::new(false),
  }))
 }
 /// A read-only canonical snapshot of an *awaiting* source frame.
 /// This does NOT detach or invalidate the original execution.
 /// Restoring it concurrently in the same WaitRegistry will fail with
 /// DuplicateSource, preventing two jobs from owning the same reply ID.
 pub fn snapshot_waiting(&self)->Option<Vec<u8>>{
  let state=lock(&self.state);
  // A snapshot must not strand an effect still held in this task's
  // local outbox. Recovery deliberately never reissues it.
  if state.finished||state.effect.is_some(){return None;}
  let awaiting=state.awaiting?;
  let inner=self.frame.checkpoint_waiting()?;
  let code=self.frame.code_image();
  // The canonical envelope binds the serialized PlanMachine snapshot
  // to the original Actor namespace, release and pending correlation.
  // It is not a signed release authorization by itself.
  encode(&Value::Record(BTreeMap::from([
   (1,Value::U64(CHECKPOINT_ENVELOPE)),
   (2,Value::U64(code.version)),
   (3,Value::Bytes(code.release_id.to_vec())),
   (4,Value::U64(self.namespace)),
   (5,Value::U64(awaiting.request_id)),
   (6,Value::Bytes(inner)),
  ]))).ok()
 }
 /// Reattach a previous WAITING PlanMachine after an explicit
 /// recovery decision. The caller supplies the original CodeImage
 /// release identity recorded with the checkpoint; this constructor
 /// never reissues an external effect.
 ///
 /// A source-level RPC can already have been dispatched before the
 /// crash, so automatic re-dispatch would duplicate external effects.
 /// The owner must arrange an existing outcome or report uncertainty.
 /// The restored Frame cannot start or re-run statements preceding await.
 pub fn restore_waiting(
  registry:&Arc<WaitRegistry>,code:Arc<CodeImage>,
  plan:Arc<ContinuationPlan>,checkpoint:&[u8],
  original_version:u64,original_release:[u8;32],
  namespace:u64,await_timeout:Duration,
 )->Result<Arc<Self>,AsyncWakeError>{
  if namespace==0{return Err(AsyncWakeError::InvalidNamespace);}
  if await_timeout.is_zero(){return Err(AsyncWakeError::InvalidTimeout);}
  if code.version!=original_version||code.release_id!=original_release{
   return Err(AsyncWakeError::WrongCodeImage);
  }
  // Verify the outer source/release/namespace binding BEFORE
  // asking PlanMachine to deserialize or allocate any frame values.
  let envelope=decode(checkpoint)
   .map_err(|e|AsyncWakeError::Plan(format!(
    "invalid async recovery envelope: {e:?}"
   )))?;
  let Value::Record(fields)=envelope else{
   return Err(AsyncWakeError::Plan("recovery envelope must be a record".into()));
  };
  if fields.len()!=6||
     fields.get(&1)!=Some(&Value::U64(CHECKPOINT_ENVELOPE))||
     fields.get(&2)!=Some(&Value::U64(original_version))||
     fields.get(&3)!=Some(&Value::Bytes(original_release.to_vec()))||
     fields.get(&4)!=Some(&Value::U64(namespace)){
   return Err(AsyncWakeError::WrongCodeImage);
  }
  let request_id=match fields.get(&5){
   Some(Value::U64(id)) if *id!=0=>*id,
   _=>return Err(AsyncWakeError::Plan("invalid pending request ID".into())),
  };
  let payload=match fields.get(&6){
   Some(Value::Bytes(bytes))=>bytes,
   _=>return Err(AsyncWakeError::Plan("missing canonical async frame".into())),
  };
  let (machine,outbox)=PlanMachine::restore(plan,payload)
   .map_err(AsyncWakeError::Plan)?;
  if machine.pending_request_id()!=Some(request_id){
   return Err(AsyncWakeError::RequestMismatch);
  }
  let frame=Frame::from_waiting(code,machine,request_id)
   .map_err(AsyncWakeError::Frame)?;
  let task=Arc::new_cyclic(|weak|Self{
   frame,outbox,registry:Arc::downgrade(registry),
   myself:weak.clone(),namespace,await_timeout,
   state:Mutex::new(TaskState{
    started:true,awaiting:None,effect:None,
    finished:false,result:None,
   }),
   // A restored waiting task is not eligible for initial admission;
   // it may only be woken by its exact registered correlation event.
   admitted:AtomicBool::new(true),
   cancel_requested:AtomicBool::new(false),
  });
  let correlation_id=((namespace as u128)<<64)|(request_id as u128);
  let Some(deadline)=Instant::now().checked_add(await_timeout) else{
   return Err(AsyncWakeError::InvalidTimeout);
  };
  let runnable:Arc<dyn Runnable>=task.clone();
  // Hold the task mutex across registration so an immediate reply
  // cannot schedule the task before Awaiting receives its ticket.
  {
   let mut state=lock(&task.state);
   let ticket=registry.register(WaitSource::Rpc(correlation_id),
    task.frame.code_image(),runnable,Some(deadline))
    .map_err(AsyncWakeError::Wait)?;
   state.awaiting=Some(Awaiting{ticket,request_id,correlation_id});
  }
  Ok(task)
 }
 pub fn code_image(&self)->Arc<CodeImage>{self.frame.code_image()}
 pub fn is_finished(&self)->bool{lock(&self.state).finished}
 pub fn is_waiting(&self)->bool{lock(&self.state).awaiting.is_some()}
 pub fn current_ticket(&self)->Option<WaitTicket>{
  lock(&self.state).awaiting.map(|a|a.ticket)
 }
 /// Taking the effect transfers the only dispatchable request object.
 pub fn take_effect(&self)->Option<PendingEffect>{
  let mut s=lock(&self.state);
  if s.finished||self.cancel_requested.load(Ordering::Acquire){
   return None;
  }
  // If timeout, cancellation or an early callback already won,
  // a late outbox consumer must not start the effect afterward.
  let wait=s.awaiting?;
  let registry=self.registry.upgrade()?;
  // Atomically claim this exact RPC ticket before transferring ownership.
  // Another dispatcher cannot claim it again, even if the first caller
  // is slow to begin I/O. Cancellation after this handoff is best-effort.
  if s.effect.is_none() ||
     !registry.claim_rpc_effect(wait.ticket,wait.correlation_id){
   s.effect=None;
   return None;
  }
  s.effect.take()
 }
 pub fn take_result(&self)->Option<AsyncOutcome>{
  lock(&self.state).result.take()
 }
 pub fn start(self:&Arc<Self>)->Result<(),AsyncWakeError>{
  if self.admitted.compare_exchange(false,true,
   Ordering::AcqRel,Ordering::Acquire).is_err(){
   return Err(AsyncWakeError::Plan("task already admitted".into()));
  }
  let Some(registry)=self.registry.upgrade() else{
   self.admitted.store(false,Ordering::Release);
   return Err(AsyncWakeError::MissingRegistry);
  };
  let runnable:Arc<dyn Runnable>=self.clone();
  if registry.enqueue_initial(runnable){Ok(())}else{
   self.admitted.store(false,Ordering::Release);
   Err(AsyncWakeError::Plan("scheduler closed".into()))
  }
 }
 /// Cooperative cancel: an already-suspended Frame is notified
 /// through its exact wait ticket. Kernel I/O cancellation is separate.
 pub fn cancel(&self){
  self.cancel_requested.store(true,Ordering::Release);
  let ticket=lock(&self.state).awaiting.map(|a|a.ticket);
  if let (Some(ticket),Some(registry))=(ticket,self.registry.upgrade()){
   let _=registry.cancel(ticket);
  }
 }
 /// Synchronously terminate a source async frame when its owning VM
 /// is shutting down. No scheduler requeue is required for an awaiting
 /// Frame to reach a terminal result. A slice already executing may
 /// finish first; the state mutex serializes the outcome.
 ///
 /// This does not roll back an external effect whose transport
 /// submission already started. The guest does not run cancel glue.
 pub fn abort_on_vm_shutdown(&self)->bool{
  self.cancel_requested.store(true,Ordering::Release);
  let mut state=lock(&self.state);
  if state.finished{return false;}
  if let Some(waiting)=state.awaiting.take(){
   if let Some(registry)=self.registry.upgrade(){
    let _=registry.cancel(waiting.ticket);
    let _=registry.take_ready(waiting.ticket);
   }
  }
  self.finish(&mut state,AsyncOutcome::Failed(AsyncWakeError::Cancelled));
  true
 }
 fn finish(&self,state:&mut TaskState,outcome:AsyncOutcome){
  state.awaiting=None;
  state.effect=None;
  state.finished=true;
  state.result=Some(outcome);
 }
 fn incoming(
  &self,awaiting:Awaiting,delivery:WaitDelivery
 )->Result<Event,AsyncWakeError>{
  let current=self.frame.code_image();
  if delivery.ticket!=awaiting.ticket||
     delivery.source!=WaitSource::Rpc(awaiting.correlation_id)||
     delivery.code.version!=current.version||
     delivery.code.release_id!=current.release_id{
   return Err(AsyncWakeError::RequestMismatch);
  }
  match delivery.event{
   WaitEvent::Rpc(body)=>Ok(Event::Reply{
    request_id:awaiting.request_id,body,
   }),
   WaitEvent::Deadline=>Ok(Event::Timeout{
    request_id:awaiting.request_id,
   }),
   WaitEvent::Cancelled=>Ok(Event::Cancel),
   WaitEvent::Io(_)|WaitEvent::LocalReply(_)|WaitEvent::Packet4(_)|WaitEvent::Timer|WaitEvent::Failed(_)=>Err(AsyncWakeError::UnexpectedEvent),
  }
 }
 fn run_slice(&self,budget:u32)->bool{
  let mut s=lock(&self.state);
  if s.finished{return false;}
  if self.cancel_requested.load(Ordering::Acquire){
   // A cancelled waiting task may already have been scheduled by its
   // ticket. Reclaim that exact ready entry before finishing; otherwise
   // the registry would retain a strong Arc to a terminal task forever.
   if let Some(wait)=s.awaiting.take(){
    if let Some(registry)=self.registry.upgrade(){
     // cancel() can race after storing the atomic flag but before
     // signalling the ticket. Force Pending -> Ready here if needed.
     let _=registry.cancel(wait.ticket);
     let _=registry.take_ready(wait.ticket);
    }
   }
   let _=self.frame.resume(Event::Cancel,1);
   self.finish(&mut s,AsyncOutcome::Failed(AsyncWakeError::Cancelled));
   return false;
  }
  let event=if let Some(waiting)=s.awaiting.take(){
   let Some(registry)=self.registry.upgrade() else{
    self.finish(&mut s,AsyncOutcome::Failed(AsyncWakeError::MissingRegistry));
    return false;
   };
   let Some(delivery)=registry.take_ready(waiting.ticket) else{
    s.awaiting=Some(waiting);
    return false;
   };
   s.effect=None;
   match self.incoming(waiting,delivery){
    Ok(event)=>event,
    Err(error)=>{
     let _=self.frame.resume(Event::Cancel,1);
     self.finish(&mut s,AsyncOutcome::Failed(error));
     return false;
    }
   }
  }else if s.started{Event::Continue}else{
   s.started=true;Event::Start
  };
  let cancelled_event=matches!(&event,Event::Cancel);
  let next=self.frame.resume(event,budget.min(MAX_SLICE));
  match next{
   Ok(Step::Yield) if cancelled_event=>{
    self.finish(&mut s,AsyncOutcome::Failed(AsyncWakeError::Cancelled));
    false
   }
   Ok(Step::Yield)=>true,
   Ok(Step::Complete(bytes))=>{
    let outcome=if cancelled_event||
      self.cancel_requested.load(Ordering::Acquire){
     AsyncOutcome::Failed(AsyncWakeError::Cancelled)
    }else{AsyncOutcome::Complete(bytes)};
    self.finish(&mut s,outcome);false
   }
   Ok(Step::Failed(reason))=>{
    let error=if cancelled_event||
      self.cancel_requested.load(Ordering::Acquire){
     AsyncWakeError::Cancelled
    }else if reason=="await timeout"{
     AsyncWakeError::Deadline
    }else{
     AsyncWakeError::Plan(reason)
    };
    self.finish(&mut s,AsyncOutcome::Failed(error));false
   }
   Err(err)=>{
    let error=if cancelled_event{AsyncWakeError::Cancelled}
     else{AsyncWakeError::Frame(err)};
    self.finish(&mut s,AsyncOutcome::Failed(error));
    false
   }
   Ok(Step::Waiting{request_id})=>{
    if self.cancel_requested.load(Ordering::Acquire){
     let _=self.frame.resume(Event::Cancel,1);
     self.finish(&mut s,AsyncOutcome::Failed(AsyncWakeError::Cancelled));
     return false;
    }
    let Some(request)=self.outbox.take() else{
     self.finish(&mut s,AsyncOutcome::Failed(AsyncWakeError::MissingRequest));
     return false;
    };
    if request.request_id!=request_id{
     self.finish(&mut s,AsyncOutcome::Failed(AsyncWakeError::RequestMismatch));
     return false;
    }
    let correlation_id=((self.namespace as u128)<<64)|(request_id as u128);
    let Some(registry)=self.registry.upgrade() else{
     self.finish(&mut s,AsyncOutcome::Failed(AsyncWakeError::MissingRegistry));
     return false;
    };
    let Some(me)=self.myself.upgrade() else{
     self.finish(&mut s,AsyncOutcome::Failed(AsyncWakeError::MissingRegistry));
     return false;
    };
    let runnable:Arc<dyn Runnable>=me;
    let Some(deadline)=Instant::now().checked_add(self.await_timeout) else{
     self.finish(&mut s,AsyncOutcome::Failed(AsyncWakeError::InvalidTimeout));
     return false;
    };
    match registry.register(
     WaitSource::Rpc(correlation_id),
     self.frame.code_image(),runnable,Some(deadline),
    ){
     Ok(ticket)=>{
      s.awaiting=Some(Awaiting{ticket,request_id,correlation_id});
      // Publish only after the registry owns this exact wait ticket.
      s.effect=Some(PendingEffect{request,correlation_id,ticket});
      if self.cancel_requested.load(Ordering::Acquire){
       let _=registry.cancel(ticket);
      }
     }
     Err(err)=>{
      let _=self.frame.resume(Event::Cancel,1);
      self.finish(&mut s,AsyncOutcome::Failed(AsyncWakeError::Wait(err)));
     }
    }
    false
   }
  }
 }
}
impl Runnable for AsyncWakeTask{
 fn run(&self,budget:usize)->bool{
  self.run_slice(budget.min(u32::MAX as usize) as u32)
 }
}


#[cfg(test)]
mod tests{
 use super::*;
 use std::thread;
 use cel_scheduler::Scheduler;
 use cel_schema::{encode,decode};
 use celc_parser::{parse,Item};
 use celc_continuation::lower;

 fn plan(source:&str)->Arc<ContinuationPlan>{
  let ast=parse(source).unwrap();
  let Item::Function(function)=&ast.items[0] else{panic!("expected fn");};
  Arc::new(lower(function).unwrap())
 }
 fn code()->Arc<CodeImage>{
  Arc::new(CodeImage::new(31,[31;32],1,()))
 }
 fn next(task:&AsyncWakeTask)->PendingEffect{
  let deadline=Instant::now()+Duration::from_secs(5);
  loop{
   if let Some(effect)=task.take_effect(){return effect;}
   assert!(!task.is_finished(),"async frame finished before await request");
   assert!(Instant::now()<deadline,"async task did not issue await");
   thread::yield_now();
  }
 }
 fn finished(task:&AsyncWakeTask)->AsyncOutcome{
  let deadline=Instant::now()+Duration::from_secs(5);
  loop{
   if task.is_finished(){return task.take_result().unwrap();}
   assert!(Instant::now()<deadline,"async task never completed");
   thread::yield_now();
  }
 }
 #[test]
 fn handed_off_source_effect_honors_pre_submission_cancellation(){
  let mut scheduler=Scheduler::new(1,2);
  let waits=Arc::new(WaitRegistry::new(scheduler.handle(),2).unwrap());
  let task=AsyncWakeTask::new(&waits,code(),plan(
   "async q():i64 -> n:i64=await fetch(),return n."
  ),1,vec![],196,Duration::from_secs(30)).unwrap();
  task.start().unwrap();
  let effect=next(&task);
  assert!(effect.cancel_before_submission(&waits));
  assert!(!effect.begin_submission(&waits));
  assert_eq!(finished(&task),AsyncOutcome::Failed(AsyncWakeError::Cancelled));
  assert_eq!(waits.stats().registered,0);
  scheduler.shutdown();
 }

 #[test]
 fn source_effect_submission_gate_cannot_be_reused(){
  let mut scheduler=Scheduler::new(1,2);
  let waits=Arc::new(WaitRegistry::new(scheduler.handle(),2).unwrap());
  let task=AsyncWakeTask::new(&waits,code(),plan(
   "async q():i64 -> n:i64=await fetch(),return n."
  ),1,vec![],197,Duration::from_secs(30)).unwrap();
  task.start().unwrap();
  let effect=next(&task);
  assert!(effect.begin_submission(&waits));
  assert!(!effect.begin_submission(&waits));
  assert!(!effect.cancel_before_submission(&waits));
  assert_eq!(waits.try_complete_rpc_ticket_owned(
   effect.ticket,effect.correlation_id,encode(&Value::I64(17)).unwrap()),
   Ok(crate::wait_registry::Wake::Scheduled));
  let AsyncOutcome::Complete(body)=finished(&task) else{panic!();};
  assert_eq!(decode(&body).unwrap(),Value::I64(17));
  scheduler.shutdown();
 }

 #[test]
 fn source_effect_claim_is_unique_across_concurrent_consumers(){
  let mut scheduler=Scheduler::new(2,2);
  let waits=Arc::new(WaitRegistry::new(scheduler.handle(),2).unwrap());
  let task=AsyncWakeTask::new(&waits,code(),plan(
   "async q():i64 -> n:i64=await fetch(),return n."
  ),1,vec![],95,Duration::from_secs(30)).unwrap();
  task.start().unwrap();
  let until=Instant::now()+Duration::from_secs(5);
  while !task.is_waiting(){
   assert!(Instant::now()<until);
   thread::yield_now();
  }
  let a=Arc::clone(&task);
  let b=Arc::clone(&task);
  let first=thread::spawn(move||a.take_effect());
  let second=thread::spawn(move||b.take_effect());
  let owned=[first.join().unwrap(),second.join().unwrap()];
  assert_eq!(owned.iter().filter(|item|item.is_some()).count(),1);
  let effect=owned.into_iter().flatten().next().unwrap();
  assert!(!waits.claim_rpc_effect(effect.ticket,effect.correlation_id));
  assert!(task.snapshot_waiting().is_some(),
   "a handed-off intent can only recover as waiting, never replay");
  assert_eq!(waits.complete_rpc(effect.correlation_id,
   encode(&Value::I64(8)).unwrap()).unwrap(),
   crate::wait_registry::Wake::Scheduled);
  let AsyncOutcome::Complete(bytes)=finished(&task) else{panic!();};
  assert_eq!(decode(&bytes).unwrap(),Value::I64(8));
  scheduler.shutdown();
 }

 #[test]
 fn two_real_source_awaits_resume_from_reply_without_replaying_first_effect(){
  let mut scheduler=Scheduler::new(2,2);
  let waits=Arc::new(WaitRegistry::new(scheduler.handle(),8).unwrap());
  let ast=plan(
   "async query(id:i64):i64 -> n:i64=await fetch(id), m:i64=await enrich(n),return m+1."
  );
  let task=AsyncWakeTask::new(&waits,code(),ast,1,
   vec![Value::I64(7)],15,Duration::from_secs(30)).unwrap();
  task.start().unwrap();
  let first=next(&task);
  assert_eq!(first.request.callee,"fetch");
  assert_eq!(first.request.arguments,vec![Value::I64(7)]);
  assert_eq!(first.correlation_id>>64,15);
  assert!(task.is_waiting());
  assert!(task.take_effect().is_none());
  assert_eq!(waits.complete_rpc(first.correlation_id,
   encode(&Value::I64(13)).unwrap()).unwrap(),
   crate::wait_registry::Wake::Scheduled);
  let second=next(&task);
  assert_eq!(second.request.callee,"enrich");
  assert_eq!(second.request.arguments,vec![Value::I64(13)]);
  assert_ne!(second.correlation_id,first.correlation_id);
  assert_eq!(waits.complete_rpc(second.correlation_id,
   encode(&Value::I64(40)).unwrap()).unwrap(),
   crate::wait_registry::Wake::Scheduled);
  let outcome=finished(&task);
  let AsyncOutcome::Complete(bytes)=outcome else{panic!("unexpected async fault");};
  assert_eq!(decode(&bytes).unwrap(),Value::I64(41));
  assert_eq!(waits.stats().registered,0);
  assert_eq!(task.take_result(),None);
  assert!(task.take_effect().is_none());
  scheduler.shutdown();
 }
 #[test]
 fn namespace_scopes_identical_continuation_request_ids_across_actors(){
  let mut scheduler=Scheduler::new(2,4);
  let waits=Arc::new(WaitRegistry::new(scheduler.handle(),4).unwrap());
  let ast=plan(
   "async query():i64 -> n:i64=await fetch(),return n."
  );
  let a=AsyncWakeTask::new(&waits,code(),Arc::clone(&ast),1,
   vec![],101,Duration::from_secs(10)).unwrap();
  let b=AsyncWakeTask::new(&waits,code(),ast,1,
   vec![],102,Duration::from_secs(10)).unwrap();
  a.start().unwrap();b.start().unwrap();
  let ea=next(&a);let eb=next(&b);
  assert_eq!(ea.request.request_id,eb.request.request_id);
  assert_ne!(ea.correlation_id,eb.correlation_id);
  assert_eq!(ea.correlation_id>>64,101);
  assert_eq!(eb.correlation_id>>64,102);
  assert_eq!(waits.complete_rpc(ea.correlation_id,
   encode(&Value::I64(5)).unwrap()).unwrap(),
   crate::wait_registry::Wake::Scheduled);
  assert_eq!(waits.complete_rpc(eb.correlation_id,
   encode(&Value::I64(6)).unwrap()).unwrap(),
   crate::wait_registry::Wake::Scheduled);
  let AsyncOutcome::Complete(one)=finished(&a) else{panic!();};
  let AsyncOutcome::Complete(two)=finished(&b) else{panic!();};
  assert_eq!(decode(&one).unwrap(),Value::I64(5));
  assert_eq!(decode(&two).unwrap(),Value::I64(6));
  scheduler.shutdown();
 }
 #[test]
 fn undispatched_wait_cannot_be_checkpointed_or_sent_after_timeout(){
  let mut scheduler=Scheduler::new(1,2);
  let waits=Arc::new(WaitRegistry::new(scheduler.handle(),2).unwrap());
  let task=AsyncWakeTask::new(&waits,code(),plan(
   "async q():i64 -> n:i64=await fetch(),return n."
  ),1,vec![],9,Duration::from_secs(1)).unwrap();
  task.start().unwrap();
  let end=Instant::now()+Duration::from_secs(5);
  while !task.is_waiting(){
   assert!(Instant::now()<end,"async wait registration missing");
   thread::yield_now();
  }
  assert!(task.snapshot_waiting().is_none(),
   "undispatched effect checkpoint must not strand the request");
  assert_eq!(waits.expire_due(
   Instant::now()+Duration::from_secs(5),1
  ),1);
  assert!(task.take_effect().is_none(),
   "expired request must never be handed to a late effect submitter");
  assert_eq!(finished(&task),
   AsyncOutcome::Failed(AsyncWakeError::Deadline));
  assert_eq!(waits.stats().registered,0);
  scheduler.shutdown();
 }
 #[test]
 fn timeout_delivers_matching_event_and_prevents_effect_replay(){
  let mut scheduler=Scheduler::new(1,2);
  let waits=Arc::new(WaitRegistry::new(scheduler.handle(),2).unwrap());
  let ast=plan(
   "async q():i64 -> n:i64=await fetch(),return n."
  );
  let task=AsyncWakeTask::new(&waits,code(),ast,1,
   vec![],7,Duration::from_millis(10)).unwrap();
  task.start().unwrap();
  let effect=next(&task);
  assert_eq!(waits.expire_due(
   Instant::now()+Duration::from_secs(1),1
  ),1);
  assert_eq!(finished(&task),
   AsyncOutcome::Failed(AsyncWakeError::Deadline));
  assert_eq!(waits.stats().registered,0);
  assert_eq!(waits.complete_rpc(effect.correlation_id,
   encode(&Value::I64(9)).unwrap()),
   Err(WaitError::UnknownSource));
  assert!(task.take_effect().is_none());
  scheduler.shutdown();
 }
 #[test]
 fn cancel_while_waiting_wakes_once_reclaims_ticket_and_pinned_image(){
  let mut scheduler=Scheduler::new(1,1);
  let waits=Arc::new(WaitRegistry::new(scheduler.handle(),2).unwrap());
  let image=code();
  let ast=plan(
   "async q():i64 -> n:i64=await fetch(),return n."
  );
  let task=AsyncWakeTask::new(&waits,Arc::clone(&image),ast,1,
   vec![],2,Duration::from_secs(10)).unwrap();
  task.start().unwrap();
  let pending=next(&task);
  assert!(Arc::strong_count(&image)>1);
  task.cancel();
  assert_eq!(finished(&task),AsyncOutcome::Failed(AsyncWakeError::Cancelled));
  assert_eq!(waits.stats().registered,0);
  assert!(task.take_effect().is_none());
  assert_eq!(waits.complete_rpc(pending.correlation_id,vec![]),
   Err(WaitError::UnknownSource));
  drop(task);drop(waits);
  // Publishing a result can wake the test before the worker drops its current runnable.
  let deadline=Instant::now()+Duration::from_secs(2);
  while Arc::strong_count(&image)>1&&Instant::now()<deadline{thread::yield_now();}
  assert_eq!(Arc::strong_count(&image),1);
  scheduler.shutdown();
 }
 #[test]
 fn wrong_rpc_key_cannot_unblock_frame_or_replay_start(){
  let mut scheduler=Scheduler::new(1,2);
  let waits=Arc::new(WaitRegistry::new(scheduler.handle(),2).unwrap());
  let ast=plan(
   "async q():i64 -> n:i64=await fetch(),return n."
  );
  let task=AsyncWakeTask::new(&waits,code(),ast,1,
   vec![],3,Duration::from_secs(10)).unwrap();
  task.start().unwrap();
  let pending=next(&task);
  assert_eq!(waits.complete_rpc(pending.correlation_id+1,vec![]),
   Err(WaitError::UnknownSource));
  assert!(task.is_waiting());
  assert!(task.take_effect().is_none());
  assert!(!task.is_finished());
  task.cancel();
  assert_eq!(finished(&task),AsyncOutcome::Failed(AsyncWakeError::Cancelled));
  scheduler.shutdown();
 }
 #[test]
 fn waiting_checkpoint_restores_reply_without_reissuing_original_effect(){
  let mut scheduler=Scheduler::new(2,2);
  let previous=Arc::new(WaitRegistry::new(scheduler.handle(),2).unwrap());
  let resumed=Arc::new(WaitRegistry::new(scheduler.handle(),2).unwrap());
  let image=code();
  let source=plan(
   "async q(n:i64):i64 -> v:i64=await fetch(n),return v+1."
  );
  let original=AsyncWakeTask::new(&previous,Arc::clone(&image),
   Arc::clone(&source),11,vec![Value::I64(4)],88,
   Duration::from_secs(10)).unwrap();
  original.start().unwrap();
  let dispatched=next(&original);
  assert_eq!(dispatched.request.arguments,vec![Value::I64(4)]);
  let checkpoint=original.snapshot_waiting().unwrap();
  assert!(!checkpoint.is_empty());
  let restored=AsyncWakeTask::restore_waiting(
   &resumed,Arc::clone(&image),source,&checkpoint,
   image.version,image.release_id,88,Duration::from_secs(10)
  ).unwrap();
  assert!(restored.is_waiting());
  assert!(restored.take_effect().is_none());
  assert!(restored.start().is_err());
  assert_eq!(resumed.complete_rpc(dispatched.correlation_id,
   encode(&Value::I64(25)).unwrap()).unwrap(),
   crate::wait_registry::Wake::Scheduled);
  let AsyncOutcome::Complete(bytes)=finished(&restored) else{panic!();};
  assert_eq!(decode(&bytes).unwrap(),Value::I64(26));
  assert_eq!(restored.snapshot_waiting(),None);
  assert_eq!(resumed.stats().registered,0);
  // In a real crash the original instance is gone; here explicitly
  // cancel the old instance rather than leaving a second live wait.
  original.cancel();
  assert_eq!(finished(&original),
   AsyncOutcome::Failed(AsyncWakeError::Cancelled));
  assert_eq!(previous.stats().registered,0);
  scheduler.shutdown();
 }
 #[test]
 fn checkpoint_recovery_refuses_concurrent_same_request_and_changed_image(){
  let mut scheduler=Scheduler::new(1,1);
  let waits=Arc::new(WaitRegistry::new(scheduler.handle(),2).unwrap());
  let src=plan(
   "async q():i64 -> v:i64=await fetch(),return v."
  );
  let image=code();
  let original=AsyncWakeTask::new(&waits,Arc::clone(&image),
   Arc::clone(&src),7,vec![],4,Duration::from_secs(5)).unwrap();
  original.start().unwrap();
  let issued=next(&original);
  let checkpoint=original.snapshot_waiting().unwrap();
  assert!(matches!(AsyncWakeTask::restore_waiting(
   &waits,Arc::clone(&image),Arc::clone(&src),&checkpoint,
   image.version,image.release_id,4,Duration::from_secs(5)
  ),Err(AsyncWakeError::Wait(WaitError::DuplicateSource))));
  // Same release but wrong Actor namespace must also fail closed.
  let alternate=Arc::new(WaitRegistry::new(scheduler.handle(),2).unwrap());
  assert!(matches!(AsyncWakeTask::restore_waiting(
   &alternate,Arc::clone(&image),Arc::clone(&src),&checkpoint,
   image.version,image.release_id,5,Duration::from_secs(5)
  ),Err(AsyncWakeError::WrongCodeImage)));
  let changed=Arc::new(CodeImage::new(32,[32;32],1,()));
  assert!(matches!(AsyncWakeTask::restore_waiting(
   &waits,changed,Arc::clone(&src),&checkpoint,
   image.version,image.release_id,4,Duration::from_secs(5)
  ),Err(AsyncWakeError::WrongCodeImage)));
  let modified=plan(
   "async q():i64 -> v:i64=await fetch(),return v+2."
  );
  let other_registry=Arc::new(WaitRegistry::new(scheduler.handle(),2).unwrap());
  assert!(matches!(AsyncWakeTask::restore_waiting(
   &other_registry,Arc::clone(&image),modified,&checkpoint,
   image.version,image.release_id,4,Duration::from_secs(5)
  ),Err(AsyncWakeError::Plan(_))));
  assert_eq!(waits.stats().registered,1);
  assert!(original.is_waiting());
  assert_eq!(waits.complete_rpc(issued.correlation_id,
   encode(&Value::I64(6)).unwrap()).unwrap(),
   crate::wait_registry::Wake::Scheduled);
  let AsyncOutcome::Complete(data)=finished(&original) else{panic!();};
  assert_eq!(decode(&data).unwrap(),Value::I64(6));
  scheduler.shutdown();
 }
 #[test]
 fn startup_is_single_admission_and_invalid_namespace_is_rejected(){
  let mut scheduler=Scheduler::new(1,2);
  let waits=Arc::new(WaitRegistry::new(scheduler.handle(),1).unwrap());
  let ast=plan("async answer():i64 -> return 12.");
  assert!(matches!(AsyncWakeTask::new(&waits,code(),Arc::clone(&ast),
   1,vec![],0,Duration::from_secs(5)),
   Err(AsyncWakeError::InvalidNamespace)));
  let task=AsyncWakeTask::new(&waits,code(),ast,1,
   vec![],4,Duration::from_secs(5)).unwrap();
  task.start().unwrap();
  assert!(task.start().is_err());
  let AsyncOutcome::Complete(bytes)=finished(&task) else{panic!();};
  assert_eq!(decode(&bytes).unwrap(),Value::I64(12));
  assert!(!task.is_waiting());
  scheduler.shutdown();
 }
}
