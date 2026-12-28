//! Bounded, indexed selective mailbox -> one-Actor-at-a-time
//! cooperative Handler execution.
//!
//! Reuses cel-mailbox's O(1) per-Handler queue indexes instead of
//! scanning thousands of unrelated messages. The Coordinator keeps
//! at most ONE in-flight Actor invocation. A bounded selective burst
//! prefers chosen tags without starving the oldest unselected message.
//! All Sender/Receiver/Host operations are nonblocking. Network I/O,
//! distributed routing, persistence and request deduplication are
//! separate follow-up integrations.
use std::sync::{Arc,Mutex,MutexGuard};
use std::time::Instant;
use cel_code_lifetime::CodeImage;
use cel_mailbox::{TaggedMailbox,Tag,SendError,SendBatchError,HandoffError};
use cel_scheduler::SchedulerHandle;
use cel_schema::Value as WireValue;
use celc_mir::sum_layout::Value;
use crate::Fault;
use crate::actor::{ActorPlan,ActorStore,ActorInvocation};

const MAX_SELECT_BURST:usize=8;
fn lock<T>(mutex:&Mutex<T>)->MutexGuard<'_,T>{
 mutex.lock().unwrap_or_else(|p|p.into_inner())
}
#[derive(Debug)]
pub struct QueuedCall{
 pub request_id:u128,
 pub handler_id:u32,
 pub arguments:Vec<Value>,
 /// The release observed when this call was admitted to the queue.
 /// If a hot update replaces it before dispatch, the call fails
 /// explicitly instead of silently executing under another image.
 pub code:Arc<CodeImage>,
 /// Optional monotonic local deadline, not a durable wall-clock time.
 /// Host polling is responsible for noticing expiry; this is not
 /// an autonomous timer or reliable distributed timeout.
 pub deadline:Option<Instant>,
}
impl QueuedCall{
 pub fn with_deadline(mut self,at:Instant)->Self{
  self.deadline=Some(at);self
 }
}
#[derive(Debug)]
pub enum IngressError{
 Invalid(Fault,QueuedCall),
 Queue(SendError<QueuedCall>),
}
/// All-or-nothing typed ingress batch: callers always recover the
/// ORIGINAL message objects on any validation or capacity failure.
#[derive(Debug)]
pub enum IngressBatchError{
 Invalid(Fault,Vec<QueuedCall>),
 Full(Vec<QueuedCall>),
 Closed(Vec<QueuedCall>),
 SequenceExhausted(Vec<QueuedCall>),
}
impl IngressBatchError{
 pub fn into_messages(self)->Vec<QueuedCall>{
  match self{
   Self::Invalid(_,calls)|Self::Full(calls)|
   Self::Closed(calls)|Self::SequenceExhausted(calls)=>calls,
  }
 }
}
#[derive(Debug,Clone,PartialEq,Eq)]
pub struct Receipt{
 pub request_id:u128,
 pub handler_id:u32,
 pub result:Result<WireValue,Fault>,
}
struct Active{
 queued:QueuedCall,
 invocation:ActorInvocation,
}
struct Drive{
 running:Option<Active>,
 selected_streak:usize,
}
/// This permit is installed ONLY by an explicit additive-compatible
/// mailbox handoff, never by ordinary ingress. It rebinds specific
/// pending old-release messages to the authenticated target release.
struct CompatibleRoute{
 old_version:u64,
 old_release:[u8;32],
 new_image:Arc<CodeImage>,
}
#[derive(Debug,Clone,PartialEq,Eq)]
pub enum InboxHandoffError{
 SameInbox,
 SourceActive,
 TargetActive,
 TargetNotEmpty,
 Incompatible(Fault),
 Mailbox(HandoffError),
}
pub struct ActorInbox{
 plan:Arc<ActorPlan>,
 store:Arc<ActorStore>,
 scheduler:SchedulerHandle,
 pending:TaggedMailbox<QueuedCall>,
 drive:Mutex<Drive>,
 admission:Mutex<()>,
 compatible:Mutex<Option<CompatibleRoute>>,
 ingress_release:Mutex<Option<(u64,[u8;32])>>,
}
impl ActorInbox{
 pub fn new(
  plan:Arc<ActorPlan>,store:Arc<ActorStore>,
  scheduler:SchedulerHandle,capacity:usize
 )->Self{
  Self{
   plan,store,scheduler,
   pending:TaggedMailbox::new(capacity),
   drive:Mutex::new(Drive{running:None,selected_streak:0}),
   admission:Mutex::new(()),
   compatible:Mutex::new(None),
   ingress_release:Mutex::new(None),
  }
 }
 /// The immutable Actor type contract used for all inbox admissions.
 pub fn contract(&self)->&celc_actor::nested_contract::ActorTypeContract{
  self.plan.contract()
 }
 pub fn len(&self)->usize{self.pending.len()}
 pub fn is_empty(&self)->bool{self.pending.is_empty()}
 pub fn available_capacity(&self)->usize{
  self.pending.available_capacity()
 }
 pub fn has_active(&self)->bool{lock(&self.drive).running.is_some()}
 /// Admit only messages with complete recursive parameter shapes and
 /// the currently installed Actor contract. Backpressure returns the
 /// ORIGINAL owned request, including its pinned CodeImage.
 #[allow(clippy::result_large_err)]
 pub fn try_send(&self,call:QueuedCall)->Result<(),IngressError>{
  if call.deadline.is_some_and(|at|Instant::now()>=at){
   return Err(IngressError::Invalid(Fault::DeadlineExceeded,call));
  }
  if let Err(fault)=self.store.check_contract(self.plan.contract()){
   return Err(IngressError::Invalid(fault,call));
  }
  if let Err(fault)=self.store.check_code(&call.code){
   return Err(IngressError::Invalid(fault,call));
  }
  let Some(handler)=self.plan.contract().handlers.iter()
   .find(|handler|handler.id==call.handler_id) else{
   return Err(IngressError::Invalid(
    Fault::InvalidPlan("unknown Actor inbox Handler".into()),call
   ));
  };
  if handler.arguments.len()!=call.arguments.len(){
   return Err(IngressError::Invalid(
    Fault::InvalidValue("Actor inbox argument count mismatch".into()),call
   ));
  }
  let validation=call.arguments.iter().zip(&handler.arguments)
   .try_for_each(|(argument,field)|field.shape.validate_value(argument)
    .map_err(|e|Fault::InvalidValue(e.0))
   );
  if let Err(fault)=validation{
   return Err(IngressError::Invalid(fault,call));
  }
  let _admission=lock(&self.admission);
  if let Err(fault)=self.store.check_contract(self.plan.contract()){
   return Err(IngressError::Invalid(fault,call));
  }
  if let Err(fault)=self.store.check_code(&call.code){
   return Err(IngressError::Invalid(fault,call));
  }
  let incoming=(call.code.version,call.code.release_id);
  let mut release=lock(&self.ingress_release);
  if release.is_some_and(|expected|expected!=incoming){
   return Err(IngressError::Invalid(
    Fault::InvalidPlan("Actor inbox cannot mix CodeImage releases".into()),
    call
   ));
  }
  match self.pending.try_send(Tag::from(call.handler_id),call){
   Ok(())=>{*release=Some(incoming);Ok(())}
   Err(err)=>Err(IngressError::Queue(err)),
  }
 }
 /// Type-check and enqueue a homogeneous release-bound batch under
 /// one mailbox lock. Failure is atomic and returns all owned calls.
 /// The queue's order is unchanged by any rejected batch.
 pub fn try_send_batch(
  &self,calls:Vec<QueuedCall>
 )->Result<(),IngressBatchError>{
  if calls.is_empty(){return Ok(());}

  let release=(calls[0].code.version,calls[0].code.release_id);
  let preflight=calls.iter().try_for_each(|call|->Result<(),Fault>{
   if (call.code.version,call.code.release_id)!=release{
    return Err(Fault::InvalidPlan(
     "Actor batch mixes CodeImage releases".into()
    ));
   }
   if call.deadline.is_some_and(|at|Instant::now()>=at){
    return Err(Fault::DeadlineExceeded);
   }
   let handler=self.plan.contract().handlers.iter()
    .find(|handler|handler.id==call.handler_id)
    .ok_or_else(||Fault::InvalidPlan("unknown batched Handler".into()))?;
   if handler.arguments.len()!=call.arguments.len(){
    return Err(Fault::InvalidValue("Actor batched argument arity mismatch".into()));
   }
   for (field,value) in handler.arguments.iter().zip(&call.arguments){
    field.shape.validate_value(value).map_err(|e|Fault::InvalidValue(e.0))?;
   }
   Ok(())
  });
  if let Err(fault)=preflight{
   return Err(IngressBatchError::Invalid(fault,calls));
  }
  let _admission=lock(&self.admission);
  if let Err(fault)=self.store.check_contract(self.plan.contract()){
   return Err(IngressBatchError::Invalid(fault,calls));
  }
  if let Err(fault)=self.store.check_code(&calls[0].code){
   return Err(IngressBatchError::Invalid(fault,calls));
  }
  let mut installed=lock(&self.ingress_release);
  if installed.is_some_and(|old|old!=release){
   return Err(IngressBatchError::Invalid(
    Fault::InvalidPlan("Actor mailbox release mismatch".into()),calls
   ));
  }
  let batch=calls.into_iter().map(|call|(
   Tag::from(call.handler_id),call
  )).collect::<Vec<_>>();
  match self.pending.try_send_batch(batch){
   Ok(())=>{
    *installed=Some(release);
    Ok(())
   }
   Err(error)=>{
    let strip=|items:Vec<(Tag,QueuedCall)>|
     items.into_iter().map(|(_,call)|call).collect();
    Err(match error{
     SendBatchError::Full(items)=>IngressBatchError::Full(strip(items)),
     SendBatchError::Closed(items)=>IngressBatchError::Closed(strip(items)),
     SendBatchError::SequenceExhausted(items)=>
      IngressBatchError::SequenceExhausted(strip(items)),
    })
   }
  }
 }
 /// Stop new admissions; existing pending and in-flight calls may
 /// still finish. A closed empty queue yields no further results.
 pub fn close(&self){self.pending.close();}
 /// Cancel only the currently running Handler. Queued requests are
 /// retained; they remain owned by the mailbox until dispatched.
 pub fn cancel_active(&self)->bool{
  let guard=lock(&self.drive);
  if let Some(active)=guard.running.as_ref(){
   active.invocation.cancel();
   true
  }else{false}
 }
 /// Stop admission and return pending requests without dropping their
 /// CodeImage pins or original payloads inside a mailbox lock.
 pub fn close_and_take_pending(&self)->Vec<QueuedCall>{
  let _admission=lock(&self.admission);
  self.pending.close_and_take_pending()
   .into_iter().map(|(_,message)|message).collect()
 }
 /// Move all pending messages to a newer *additive-compatible*
 /// Actor inbox without copying payloads or changing their FIFO order.
 /// Both inboxes must have no running Handler; the destination must
 /// be empty. Transfer is atomic inside the existing TaggedMailbox's
 /// two-queue lock, with a deterministic outer admission lock order.
 ///
 /// Call only AFTER the ActorStore publishes the new release and
 /// quiesces/commits the previous active Handler. The permit binds the
 /// source's unique accepted release to the specified new CodeImage;
 /// it does not authorize arbitrary old-release incoming messages.
 pub fn handoff_compatible_to(
  &self,destination:&Self,new_image:Arc<CodeImage>
 )->Result<usize,InboxHandoffError>{
  if std::ptr::eq(self,destination){
   return Err(InboxHandoffError::SameInbox);
  }
  self.plan.contract().require_additive(destination.plan.contract())
   .map_err(|e|InboxHandoffError::Incompatible(
    Fault::InvalidPlan(e.0)
   ))?;
  let own=self as *const Self as usize;
  let other=destination as *const Self as usize;
  // No sender can race the source-close/target-append interval.
  let (_source_gate,_target_gate)=if own<other{
   (lock(&self.admission),lock(&destination.admission))
  }else{
   let target=lock(&destination.admission);
   let source=lock(&self.admission);
   (source,target)
  };
  // The same deterministic lock ordering prevents opposite-direction
  // inbox migrations from deadlocking with another migration.
  let (source_drive,target_drive)=if own<other{
   (lock(&self.drive),lock(&destination.drive))
  }else{
   let target=lock(&destination.drive);
   let source=lock(&self.drive);
   (source,target)
  };
  if source_drive.running.is_some(){
   return Err(InboxHandoffError::SourceActive);
  }
  if target_drive.running.is_some(){
   return Err(InboxHandoffError::TargetActive);
  }
  if !destination.pending.is_empty(){
   return Err(InboxHandoffError::TargetNotEmpty);
  }
  destination.store.check_contract(destination.plan.contract())
   .map_err(InboxHandoffError::Incompatible)?;
  destination.store.check_code(&new_image)
   .map_err(InboxHandoffError::Incompatible)?;
  let source_release=*lock(&self.ingress_release);
  let mut target_release=lock(&destination.ingress_release);
  if target_release.is_some_and(|r|
   r!=(new_image.version,new_image.release_id)
  ){
   return Err(InboxHandoffError::Incompatible(
    Fault::InvalidPlan("target inbox is pinned to another release".into())
   ));
  }
  if !self.pending.is_empty()&&lock(&self.compatible).is_some(){
   return Err(InboxHandoffError::Incompatible(
    Fault::InvalidPlan("multi-hop compatible handoff requires revalidation".into())
   ));
  }
  if !self.pending.is_empty()&&source_release.is_none(){
   return Err(InboxHandoffError::Incompatible(
    Fault::InvalidPlan("source inbox release is not established".into())
   ));
  }
  let mut permit=lock(&destination.compatible);
  let count=self.pending.try_handoff_to(&destination.pending)
   .map_err(InboxHandoffError::Mailbox)?;
  if count>0{
   let (old_version,old_release)=source_release
    .expect("nonempty source inbox has established release");
   *permit=Some(CompatibleRoute{
    old_version,old_release,
    new_image:Arc::clone(&new_image)
   });
   // Migration logically installs the destination release even before
   // the next fresh sender arrives; it must not accept an old image.
   *target_release=Some((new_image.version,new_image.release_id));
  }
  Ok(count)
 }
 /// Drive at most ONE completion or start at most ONE new execution.
 /// The operation never waits for a Handler or Scheduler thread.
 ///
 /// In selected mode, seven consecutive preferred messages may jump
 /// ahead of older unmatched tags; the eighth dispatch always takes
 /// the oldest global message. A preferred miss falls back to global
 /// FIFO immediately. This prevents starvation with an indexed
 /// selective receive cost proportional to preferred.len().
 pub fn pump(&self,preferred:&[Tag])->Option<Receipt>{
  let mut drive=lock(&self.drive);
  if let Some(active)=drive.running.as_ref(){
   if active.queued.deadline.is_some_and(|at|Instant::now()>=at){
    active.invocation.cancel();
    if !active.invocation.is_finished(){return None;}
    let expired=drive.running.take().expect("active expired request");
    let receipt=Receipt{
     request_id:expired.queued.request_id,
     handler_id:expired.queued.handler_id,
     result:Err(Fault::DeadlineExceeded),
    };
    drop(drive);
    drop(expired);
    return Some(receipt);
   }
   if !active.invocation.is_finished(){return None;}
  }
  if let Some(active)=drive.running.take(){
   let receipt=Receipt{
    request_id:active.queued.request_id,
    handler_id:active.queued.handler_id,
    result:self.store.commit(&active.invocation).and_then(|reply|
     reply.ok_or_else(||Fault::InvalidPlan(
      "finished Actor invocation has no terminal result".into()
     ))),
   };
   drop(drive);
   drop(active);
   return Some(receipt);
  }
  let choose_preferred=!preferred.is_empty()&&
    drive.selected_streak<MAX_SELECT_BURST-1;
  let selected=if choose_preferred{
   self.pending.try_recv_select(preferred).ok().flatten()
  }else{None};
  let (preferred_hit,next)=if let Some(selected)=selected{
   (true,Some(selected))
  }else{
   (false,self.pending.try_recv_any().ok().flatten())
  };
  let (_,call)=next?;
  if call.deadline.is_some_and(|at|Instant::now()>=at){
   let receipt=Receipt{
    request_id:call.request_id,handler_id:call.handler_id,
    result:Err(Fault::DeadlineExceeded),
   };
   drop(drive);drop(call);
   return Some(receipt);
  }
  if preferred_hit{
   drive.selected_streak+=1;
  }else{drive.selected_streak=0;}
  let execution_image={
   let compatible=lock(&self.compatible);
   if let Some(route)=compatible.as_ref(){
    if call.code.version==route.old_version&&
       call.code.release_id==route.old_release{
     Arc::clone(&route.new_image)
    }else{Arc::clone(&call.code)}
   }else{Arc::clone(&call.code)}
  };
  match self.store.start(
   &self.plan,execution_image,
   call.handler_id,&call.arguments
  ){
   Ok(invocation)=>{
    if !invocation.enqueue(&self.scheduler){
     let receipt=Receipt{
      request_id:call.request_id,handler_id:call.handler_id,
      result:Err(Fault::InvalidPlan(
       "Actor Scheduler refused invocation admission".into()
      )),
     };
     drop(drive);drop(invocation);drop(call);
     return Some(receipt);
    }
    drive.running=Some(Active{queued:call,invocation});
    None
   }
   Err(fault)=>{
    let receipt=Receipt{
     request_id:call.request_id,handler_id:call.handler_id,
     result:Err(fault),
    };
    drop(drive);drop(call);
    Some(receipt)
   }
  }
 }
}

#[cfg(test)]
mod tests{
 use super::*;
 use cel_scheduler::Scheduler;
 use celc_parser::parse;
 use std::time::{Duration,Instant};
 fn source(extra:&str)->String{
  let extra = if extra.is_empty() { String::new() } else { format!(", {extra}") };
  format!(r#"
   module app.mailbox.
   actor Counter{{
    state{{count:u64=0{extra}}}
    Add(value:u64):u64 ->
     state.count+=value, return state.count.
    Read():u64 -> return state.count.
   }}
  "#)
 }
 fn plan(extra:&str,version:u32)->Arc<ActorPlan>{
  Arc::new(ActorPlan::compile(
   &parse(&source(extra)).unwrap(),"Counter",version
  ).unwrap())
 }
 fn code(version:u64,schema:u32)->Arc<CodeImage>{
  Arc::new(CodeImage::new(version,[version as u8;32],schema,()))
 }
 fn call(id:u128,handler_id:u32,args:Vec<Value>,image:&Arc<CodeImage>)->QueuedCall{
  QueuedCall{
   request_id:id,handler_id,arguments:args,
   code:Arc::clone(image),deadline:None
  }
 }
 fn next_receipt(inbox:&ActorInbox,preferred:&[Tag])->Receipt{
  let deadline=Instant::now()+Duration::from_secs(5);
  while Instant::now()<deadline{
   if let Some(receipt)=inbox.pump(preferred){return receipt;}
   std::thread::sleep(Duration::from_millis(1));
  }
  panic!("Actor inbox did not advance within test deadline");
 }
 #[test]
 fn selective_handler_fifo_has_bounded_burst_and_global_fairness(){
  let mut scheduler=Scheduler::new(2,4);
  let plan=plan("",1);
  let image=code(1,1);
  let store=Arc::new(ActorStore::new_pinned(
   &plan,&plan.contract().state_initial,0,Arc::clone(&image)
  ).unwrap());
  let inbox=ActorInbox::new(plan,Arc::clone(&store),scheduler.handle(),16);
  inbox.try_send(call(1,1,vec![Value::U64(5)],&image)).unwrap();
  for id in 2..=9{
   inbox.try_send(call(id,2,vec![],&image)).unwrap();
  }
  let mut got=Vec::new();
  for _ in 0..9{
   got.push(next_receipt(&inbox,&[2]));
  }
  assert_eq!(got.len(),9);
  for receipt in &got[..7]{
   assert_eq!(receipt.handler_id,2);
   assert_eq!(receipt.result,Ok(WireValue::U64(0)));
  }
  assert_eq!(got[7].request_id,1);
  assert_eq!(got[7].result,Ok(WireValue::U64(5)));
  assert_eq!(got[8].request_id,9);
  assert_eq!(got[8].result,Ok(WireValue::U64(5)));
  assert_eq!(inbox.len(),0);
  assert_eq!(store.snapshot().0,9);
  scheduler.shutdown();
 }
 #[test]
 fn inbox_backpressure_and_invalid_types_return_original_owned_messages(){
  let mut scheduler=Scheduler::new(1,3);
  let plan=plan("",1);
  let image=code(1,1);
  let store=Arc::new(ActorStore::new_pinned(
   &plan,&plan.contract().state_initial,0,Arc::clone(&image)
  ).unwrap());
  let inbox=ActorInbox::new(plan,store,scheduler.handle(),1);
  inbox.try_send(call(1,2,vec![],&image)).unwrap();
  match inbox.try_send(call(2,1,vec![Value::U64(99)],&image)){
   Err(IngressError::Queue(SendError::Full(pending)))=>{
    assert_eq!(pending.request_id,2);
    assert_eq!(pending.arguments,vec![Value::U64(99)]);
   }
   other=>panic!("unexpected send result {other:?}"),
  }
  match inbox.try_send(call(3,1,vec![Value::Bool(true)],&image)){
   Err(IngressError::Invalid(Fault::InvalidValue(_),pending))=>
    assert_eq!(pending.request_id,3),
   other=>panic!("unexpected invalid result {other:?}"),
  }
  let drained=inbox.close_and_take_pending();
  assert_eq!(drained.len(),1);
  assert_eq!(drained[0].request_id,1);
  assert!(matches!(
   inbox.try_send(call(4,2,vec![],&image)),
   Err(IngressError::Queue(SendError::Closed(_)))
  ));
  scheduler.shutdown();
 }
 #[test]
 fn expired_queued_request_never_enters_handler_or_changes_actor_state(){
  let mut scheduler=Scheduler::new(1,4);
  let plan=plan("",1);
  let image=code(1,1);
  let store=Arc::new(ActorStore::new_pinned(
   &plan,&plan.contract().state_initial,10,Arc::clone(&image)
  ).unwrap());
  let inbox=ActorInbox::new(plan,Arc::clone(&store),scheduler.handle(),4);
  let deadline=Instant::now()-Duration::from_millis(1);
  match inbox.try_send(
   call(10,1,vec![Value::U64(99)],&image).with_deadline(deadline)
  ){
   Err(IngressError::Invalid(Fault::DeadlineExceeded,old))=>
    assert_eq!(old.request_id,10),
   other=>panic!("unexpected expired request admission {other:?}"),
  }
  let deferred=Instant::now()+Duration::from_secs(10);
  inbox.try_send(
   call(11,1,vec![Value::U64(99)],&image).with_deadline(deferred)
  ).unwrap();
  // Deterministic test of queue-age expiry before it can be dispatched.
  let mut pending=inbox.close_and_take_pending();
  pending[0].deadline=Some(Instant::now()-Duration::from_millis(1));
  // Reconstruct the ticket in a fresh queue with a pre-expired
  // deadline only for dispatch-path testing (bypasses try_send check).
  let reopened=ActorInbox::new(
   Arc::clone(&inbox.plan),Arc::clone(&store),scheduler.handle(),4
  );
  reopened.pending.try_send(1,pending.remove(0)).unwrap();
  let receipt=next_receipt(&reopened,&[]);
  assert_eq!(receipt.request_id,11);
  assert_eq!(receipt.result,Err(Fault::DeadlineExceeded));
  assert_eq!(store.snapshot().0,10);
  scheduler.shutdown();
 }
 #[test]
 fn running_request_expiry_cancels_even_a_completed_uncommitted_result(){
  let mut scheduler=Scheduler::new(2,2);
  let plan=plan("",1);
  let image=code(1,1);
  let store=Arc::new(ActorStore::new_pinned(
   &plan,&plan.contract().state_initial,7,Arc::clone(&image)
  ).unwrap());
  let inbox=ActorInbox::new(plan,Arc::clone(&store),scheduler.handle(),4);
  let before=store.snapshot();
  inbox.try_send(
   call(20,1,vec![Value::U64(88)],&image)
    .with_deadline(Instant::now()+Duration::from_secs(30))
  ).unwrap();
  assert!(inbox.pump(&[]).is_none());
  assert!(inbox.has_active());
  // Force a deterministic deadline transition without waiting for a
  // wall-clock timer; only pump is responsible for enforcement.
  {
   let mut drive=lock(&inbox.drive);
   drive.running.as_mut().unwrap().queued.deadline=
    Some(Instant::now()-Duration::from_millis(1));
  }
  let receipt=next_receipt(&inbox,&[]);
  assert_eq!(receipt.request_id,20);
  assert_eq!(receipt.result,Err(Fault::DeadlineExceeded));
  assert!(!inbox.has_active());
  assert_eq!(store.snapshot(),before);
  scheduler.shutdown();
 }
 #[test]
 fn compatible_hot_upgrade_moves_pending_calls_atomically_and_rebinds_release(){
  let mut scheduler=Scheduler::new(2,4);
  let previous=plan("",1);
  let newer=plan("last:Option<u64>=None()",2);
  let old_image=code(1,1);
  let new_image=code(2,2);
  let store=Arc::new(ActorStore::new_pinned(
   &previous,&previous.contract().state_initial,6,
   Arc::clone(&old_image)
  ).unwrap());
  let old_inbox=ActorInbox::new(
   Arc::clone(&previous),Arc::clone(&store),scheduler.handle(),4
  );
  old_inbox.try_send(call(101,1,vec![Value::U64(3)],&old_image)).unwrap();
  old_inbox.try_send(call(102,1,vec![Value::U64(4)],&old_image)).unwrap();
  store.upgrade_additive(&previous,&newer,Arc::clone(&new_image)).unwrap();
  let destination=ActorInbox::new(
   newer,Arc::clone(&store),scheduler.handle(),8
  );
  assert_eq!(old_inbox.handoff_compatible_to(
   &destination,Arc::clone(&new_image)
  ).unwrap(),2);
  assert_eq!(old_inbox.len(),0);
  assert_eq!(destination.len(),2);
  destination.try_send(call(103,2,vec![],&new_image)).unwrap();
  let first=next_receipt(&destination,&[]);
  let second=next_receipt(&destination,&[]);
  let third=next_receipt(&destination,&[]);
  assert_eq!(first.request_id,101);
  assert_eq!(second.request_id,102);
  assert_eq!(third.request_id,103);
  assert_eq!(first.result,Ok(WireValue::U64(3)));
  assert_eq!(second.result,Ok(WireValue::U64(7)));
  assert_eq!(third.result,Ok(WireValue::U64(7)));
  assert_eq!(store.snapshot().0,10); // 6 + upgrade + three calls
  scheduler.shutdown();
 }
 #[test]
 fn failed_handoff_leaves_source_and_target_queues_intact(){
  let mut scheduler=Scheduler::new(2,4);
  let previous=plan("",1);
  let newer=plan("last:Option<u64>=None()",2);
  let old_image=code(1,1);
  let new_image=code(2,2);
  let store=Arc::new(ActorStore::new_pinned(
   &previous,&previous.contract().state_initial,6,
   Arc::clone(&old_image)
  ).unwrap());
  let source=ActorInbox::new(previous.clone(),
   Arc::clone(&store),scheduler.handle(),4);
  source.try_send(call(1,1,vec![Value::U64(1)],&old_image)).unwrap();
  source.try_send(call(2,1,vec![Value::U64(2)],&old_image)).unwrap();
  store.upgrade_additive(&previous,&newer,Arc::clone(&new_image)).unwrap();
  let too_small=ActorInbox::new(newer,Arc::clone(&store),
   scheduler.handle(),1);
  assert_eq!(source.handoff_compatible_to(&too_small,new_image),
   Err(InboxHandoffError::Mailbox(HandoffError::DestinationFull)));
  assert_eq!(source.len(),2);
  assert_eq!(too_small.len(),0);
  assert_eq!(source.close_and_take_pending().len(),2);
  scheduler.shutdown();
 }
 #[test]
 fn queued_old_release_does_not_execute_against_upgraded_actor(){
  let mut scheduler=Scheduler::new(1,4);
  let old=plan("",1);
  let next=plan("last:Option<u64>=None()",2);
  let old_image=code(1,1);
  let new_image=code(2,2);
  let store=Arc::new(ActorStore::new_pinned(
   &old,&old.contract().state_initial,3,Arc::clone(&old_image)
  ).unwrap());
  let inbox=ActorInbox::new(Arc::clone(&old),Arc::clone(&store),
   scheduler.handle(),4);
  inbox.try_send(call(11,1,vec![Value::U64(3)],&old_image)).unwrap();
  store.upgrade_additive(&old,&next,Arc::clone(&new_image)).unwrap();
  let receipt=next_receipt(&inbox,&[]);
  assert_eq!(receipt.request_id,11);
  assert!(matches!(receipt.result,Err(Fault::InvalidPlan(_))));
  assert_eq!(store.snapshot().0,4);
  assert!(matches!(
   inbox.try_send(call(12,2,vec![],&old_image)),
   Err(IngressError::Invalid(_, _))
  ));
  let new_inbox=ActorInbox::new(next,Arc::clone(&store),
   scheduler.handle(),4);
  new_inbox.try_send(call(13,1,vec![Value::U64(7)],&new_image)).unwrap();
  assert_eq!(next_receipt(&new_inbox,&[]).result,Ok(WireValue::U64(7)));
  assert_eq!(store.snapshot().0,5);
  scheduler.shutdown();
 }
}
