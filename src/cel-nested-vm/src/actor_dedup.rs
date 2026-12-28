//! Bounded per-Actor request deduplication and response replay.
//! A repeated request ID with different Handler, typed arguments, or
//! CodeImage identity is rejected; it cannot be silently coalesced.
//! This guarantees at-most-one local queue admission during retention,
//! NOT durable exactly-once effects across process failures.
use std::collections::{HashMap,HashSet,VecDeque};
use std::sync::{Arc,Mutex,MutexGuard};
use std::time::{Duration,Instant};
use sha2::{Digest,Sha256};
use celc_actor::nested_contract::ActorTypeContract;
use cel_mailbox::{Tag,SendError};
use crate::actor_inbox::{ActorInbox,QueuedCall,Receipt,IngressError,IngressBatchError};
use crate::Fault;

fn lock<T>(m:&Mutex<T>)->MutexGuard<'_,T>{
 m.lock().unwrap_or_else(|p|p.into_inner())
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum Duplicate{Pending,Replayed(Receipt)}
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum Admit{Queued,Duplicate(Duplicate)}
/// A batch is either fully admitted, or every original owned message
/// is returned. Any existing request ID or duplicate within the batch
/// rejects the entire batch instead of silently dropping elements.
#[derive(Debug)]
pub enum BatchAdmissionError{
 Invalid(Fault,Vec<QueuedCall>),
 Conflict(Vec<QueuedCall>),
 Capacity(Vec<QueuedCall>),
 Inbox(IngressBatchError),
}
impl BatchAdmissionError{
 pub fn into_calls(self)->Vec<QueuedCall>{
  match self{
   Self::Invalid(_,calls)|Self::Conflict(calls)|Self::Capacity(calls)=>calls,
   Self::Inbox(err)=>err.into_messages(),
  }
 }
}

#[derive(Debug)]
pub enum AdmissionError{
 Invalid(Fault,QueuedCall),Conflict(QueuedCall),
 Capacity(QueuedCall),Inbox(IngressError),
}
impl AdmissionError{
 pub fn into_call(self)->QueuedCall{
  match self{
   Self::Invalid(_,call)|Self::Conflict(call)|Self::Capacity(call)=>call,
   Self::Inbox(IngressError::Invalid(_,call))=>call,
   Self::Inbox(IngressError::Queue(SendError::Full(call)))=>call,
   Self::Inbox(IngressError::Queue(SendError::Closed(call)))=>call,
   Self::Inbox(IngressError::Queue(SendError::SequenceExhausted(call)))=>call,
  }
 }
}
#[derive(Clone)]
enum Status{
 Pending,
 Completed{receipt:Receipt,expires_at:Instant},
}
struct Entry{fingerprint:[u8;32],status:Status}
struct Index{entries:HashMap<u128,Entry>,expiries:VecDeque<(Instant,u128)>}
pub struct DeduplicatedInbox{
 inbox:Arc<ActorInbox>,
 contract:Arc<ActorTypeContract>,
 index:Mutex<Index>,
 capacity:usize,
 retention:Duration,
}
impl DeduplicatedInbox{
 pub fn new(
  inbox:Arc<ActorInbox>,contract:Arc<ActorTypeContract>,
  capacity:usize,retention:Duration
 )->Result<Self,Fault>{
  if capacity==0||retention.is_zero(){
   return Err(Fault::InvalidPlan(
    "request deduplication needs bounded capacity and nonzero retention".into()
   ));
  }
  let target=inbox.contract();
  if target.actor_type_id!=contract.actor_type_id||
     target.version!=contract.version||
     target.directory_hash!=contract.directory_hash{
   return Err(Fault::InvalidPlan(
    "dedup cache type directory does not match the target ActorInbox".into()
   ));
  }
  Ok(Self{
   inbox,contract,index:Mutex::new(Index{entries:HashMap::new(),expiries:VecDeque::new()}),
   capacity,retention,
  })
 }
 fn fingerprint(&self,call:&QueuedCall)->Result<[u8;32],Fault>{
  let handler=self.contract.handlers.iter().find(|h|h.id==call.handler_id)
   .ok_or_else(||Fault::InvalidValue("unknown dedup Handler ID".into()))?;
  if handler.arguments.len()!=call.arguments.len(){
   return Err(Fault::InvalidValue("dedup argument count mismatch".into()));
  }
  let mut sha=Sha256::new();
  sha.update(b"cel.actor.request.v1\0");
  sha.update(self.contract.actor_type_id.to_le_bytes());
  sha.update(self.contract.version.to_le_bytes());
  sha.update(self.contract.directory_hash);
  sha.update(call.handler_id.to_le_bytes());
  sha.update(call.code.version.to_le_bytes());
  sha.update(call.code.release_id);
  sha.update((call.arguments.len() as u32).to_le_bytes());
  for (value,field) in call.arguments.iter().zip(&handler.arguments){
   let payload=field.shape.encode(value)
    .map_err(|e|Fault::InvalidValue(e.0))?;
   sha.update(field.id.to_le_bytes());
   sha.update((payload.len() as u32).to_le_bytes());
   sha.update(&payload);
  }
  Ok(sha.finalize().into())
 }
 /// Amortized O(1) ordered expiry eviction (#34): completed entries are pushed in monotonic
 /// `Instant::now() + self.retention` order under `self.index`, avoiding full-table `retain`.
 fn purge(index:&mut Index,now:Instant){
  while let Some(&(exp,id))=index.expiries.front(){
   if exp>now{break;}
   index.expiries.pop_front();
   let should_remove=index.entries.get(&id).is_some_and(|entry|
    matches!(&entry.status,Status::Completed{expires_at,..} if *expires_at<=now)
   );
   if should_remove{
    index.entries.remove(&id);
   }
  }
 }
 /// Serializes reservation plus mailbox admission under one lock.
 /// Retries with identical typed payloads are merged, but their local
 /// deadline does not change the original in-flight request deadline.
 #[allow(clippy::result_large_err)]
 pub fn submit(&self,call:QueuedCall)->Result<Admit,AdmissionError>{
  let signature=match self.fingerprint(&call){
   Ok(signature)=>signature,
   Err(fault)=>return Err(AdmissionError::Invalid(fault,call)),
  };
  let mut index=lock(&self.index);
  Self::purge(&mut index,Instant::now());
  if let Some(old)=index.entries.get(&call.request_id){
   if old.fingerprint!=signature{return Err(AdmissionError::Conflict(call));}
   return Ok(Admit::Duplicate(match &old.status{
    Status::Pending=>Duplicate::Pending,
    Status::Completed{receipt,..}=>Duplicate::Replayed(receipt.clone()),
   }));
  }
  if index.entries.len()>=self.capacity{
   return Err(AdmissionError::Capacity(call));
  }
  let id=call.request_id;
  match self.inbox.try_send(call){
   Ok(())=>{
    index.entries.insert(id,Entry{fingerprint:signature,status:Status::Pending});
    Ok(Admit::Queued)
   }
   Err(error)=>Err(AdmissionError::Inbox(error)),
  }
 }
 /// Atomically reserve all request IDs and admit the whole mailbox
 /// batch. No duplicate is silently collapsed in a batch: callers
 /// explicitly retry individual duplicate IDs for replay semantics.
 pub fn submit_batch(
  &self,calls:Vec<QueuedCall>
 )->Result<(),BatchAdmissionError>{
  if calls.is_empty(){return Ok(());}
  let mut signatures=Vec::with_capacity(calls.len());
  for index in 0..calls.len(){
   let signature=match self.fingerprint(&calls[index]){
    Ok(signature)=>signature,
    Err(fault)=>return Err(BatchAdmissionError::Invalid(fault,calls)),
   };
   signatures.push((calls[index].request_id,signature));
  }
  let mut index=lock(&self.index);
  Self::purge(&mut index,Instant::now());
  let mut seen=HashSet::new();
  if signatures.iter().any(|(id,_)|
    !seen.insert(*id)||index.entries.contains_key(id)
   ){
   return Err(BatchAdmissionError::Conflict(calls));
  }
  if calls.len()>self.capacity.saturating_sub(index.entries.len()){
   return Err(BatchAdmissionError::Capacity(calls));
  }
  self.inbox.try_send_batch(calls)
   .map_err(BatchAdmissionError::Inbox)?;
  for (id,fingerprint) in signatures{
   index.entries.insert(id,Entry{
    fingerprint,status:Status::Pending
   });
  }
  Ok(())
 }
 /// On completion, store the already committed Actor receipt once.
 /// A successful reply is never synthesized before state revision CAS.
 pub fn pump(&self,preferred:&[Tag])->Option<Receipt>{
  let receipt=self.inbox.pump(preferred)?;
  let mut index=lock(&self.index);
  if let Some(entry)=index.entries.get_mut(&receipt.request_id){
   if matches!(entry.status,Status::Pending){
    let expiry=Instant::now().checked_add(self.retention)
     .unwrap_or_else(Instant::now);
    entry.status=Status::Completed{
     receipt:receipt.clone(),expires_at:expiry
    };
    index.expiries.push_back((expiry,receipt.request_id));
   }
  }
  Some(receipt)
 }
 /// Encode a finished receipt with the standard CELRESP1 envelope.
 /// Failure replies have no business payload and never expose internal
 /// arithmetic, executor, or Actor state details.
 pub fn wire_response(&self,receipt:&Receipt)->Result<Vec<u8>,Fault>{
  use cel_wire::{response,ResponseStatus,WireResponse};
  use cel_schema::Value as WireValue;
  let status=match &receipt.result{
   Ok(_)=>ResponseStatus::Ok,
   Err(Fault::Cancelled|Fault::DeadlineExceeded)=>ResponseStatus::Cancelled,
   Err(Fault::InvalidPlan(_)|Fault::InvalidValue(_)|Fault::WrongVariant|Fault::DepthExceeded|Fault::MemoryExceeded|Fault::OutputExceeded)=>
    ResponseStatus::Rejected,
   Err(Fault::Arithmetic|Fault::ExplicitTrap|Fault::AlreadyFinished|Fault::Exception{..})=>
    ResponseStatus::Internal,
  };
  let payload=match &receipt.result{
   Ok(value)=>value.clone(),
   Err(_)=>WireValue::Null,
  };
  if let Ok(value)=&receipt.result{
   let handler=self.contract.handlers.iter()
    .find(|h|h.id==receipt.handler_id)
    .ok_or_else(||Fault::InvalidPlan("unknown reply Handler".into()))?;
   match &handler.output{
    None if value==&WireValue::Null=>{},
    Some(shape)=>{
     celc_actor::nested_contract::decode_typed(shape,value)
      .map_err(|e|Fault::InvalidValue(e.0))?;
    },
    _=>return Err(Fault::InvalidValue(
     "Actor replay success payload mismatches its return type".into()
    )),
   }
  }
  response::encode(&WireResponse{
   actor_type_id:self.contract.actor_type_id,
   client_schema_version:self.contract.version,
   handler_id:receipt.handler_id,
   request_id:receipt.request_id,
   status,value:payload
  }).map_err(|e|Fault::InvalidValue(format!(
   "cannot encode canonical CELRESP1 replay: {e:?}"
  )))
 }
 pub fn lookup(&self,id:u128)->Option<Duplicate>{
  let mut index=lock(&self.index);
  Self::purge(&mut index,Instant::now());
  Some(match &index.entries.get(&id)?.status{
   Status::Pending=>Duplicate::Pending,
   Status::Completed{receipt,..}=>Duplicate::Replayed(receipt.clone()),
  })
 }
 /// Return original unprocessed requests for handoff, releasing only
 /// their reservations. Already completed replay entries remain.
 pub fn close_and_take_pending(&self)->Vec<QueuedCall>{
  let mut index=lock(&self.index);
  let calls=self.inbox.close_and_take_pending();
  for call in &calls{index.entries.remove(&call.request_id);}
  calls
 }
 pub fn sweep(&self)->usize{
  let mut index=lock(&self.index);
  let before=index.entries.len();
  Self::purge(&mut index,Instant::now());
  before-index.entries.len()
 }
 pub fn tracked(&self)->usize{lock(&self.index).entries.len()}
 /// Observe queue depth without exposing an unguarded ingress
 /// handle that could bypass request ID reservations.
 pub fn mailbox_len(&self)->usize{self.inbox.len()}
}

#[cfg(test)]
mod tests{
 use super::*;
 use std::thread;
 use cel_code_lifetime::CodeImage;
 use celc_mir::sum_layout::Value;
 use celc_parser::parse;
 use cel_scheduler::Scheduler;
 use cel_schema::Value as WireValue;
 fn setup(capacity:usize,retention:Duration)->(
  Scheduler,Arc<CodeImage>,DeduplicatedInbox
 ){
  let program=parse(
   "actor Counter{state{count:u64=0} Add(value:u64):u64 -> state.count+=value,return state.count. Read():u64 -> return state.count.}"
  ).unwrap();
  let plan=Arc::new(crate::actor::ActorPlan::compile(
   &program,"Counter",1
  ).unwrap());
  let code=Arc::new(CodeImage::new(1,[7;32],1,()));
  let store=Arc::new(crate::actor::ActorStore::new_pinned(
   &plan,&plan.contract().state_initial,0,Arc::clone(&code)
  ).unwrap());
  let scheduler=Scheduler::new(2,4);
  let inbox=Arc::new(ActorInbox::new(
   Arc::clone(&plan),store,scheduler.handle(),16
  ));
  let dedup=DeduplicatedInbox::new(
   inbox,Arc::clone(&plan.contract),capacity,retention
  ).unwrap();
  (scheduler,code,dedup)
 }
 fn call(id:u128,handler_id:u32,args:Vec<Value>,
  code:&Arc<CodeImage>)->QueuedCall{
  QueuedCall{
   request_id:id,handler_id,arguments:args,code:Arc::clone(code),
   deadline:None,
  }
 }
 fn receipt(inbox:&DeduplicatedInbox)->Receipt{
  let until=Instant::now()+Duration::from_secs(5);
  loop{
   if let Some(result)=inbox.pump(&[]){return result;}
   assert!(Instant::now()<until,"dedup test Actor did not complete");
   thread::yield_now();
  }
 }
 #[test]
 fn retries_merge_while_pending_then_replay_committed_reply(){
  let (mut scheduler,code,dedup)=setup(8,Duration::from_secs(30));
  let original=call(11,1,vec![Value::U64(5)],&code);
  assert_eq!(dedup.submit(original).unwrap(),Admit::Queued);
  assert_eq!(dedup.submit(call(11,1,vec![Value::U64(5)],&code)).unwrap(),
   Admit::Duplicate(Duplicate::Pending));
  assert_eq!(dedup.mailbox_len(),1);
  let result=receipt(&dedup);
  assert_eq!(result.request_id,11);
  assert_eq!(result.result,Ok(WireValue::U64(5)));
  assert_eq!(dedup.submit(call(11,1,vec![Value::U64(5)],&code)).unwrap(),
   Admit::Duplicate(Duplicate::Replayed(result.clone())));
  assert_eq!(dedup.lookup(11),Some(Duplicate::Replayed(result)));
  assert_eq!(dedup.mailbox_len(),0);
  scheduler.shutdown();
 }
 #[test]
 fn replay_serializes_canonical_ucelresp_and_preserves_128_bit_request_id(){
  let (mut scheduler,code,dedup)=setup(4,Duration::from_secs(30));
  let id=0xfedc_ba98_7654_3210_0123_4567_89ab_cdef_u128;
  assert_eq!(dedup.submit(call(id,1,vec![Value::U64(9)],&code)).unwrap(),
   Admit::Queued);
  let completed=receipt(&dedup);
  let bytes=dedup.wire_response(&completed).unwrap();
  let decoded=cel_wire::response::decode(&bytes).unwrap();
  assert_eq!(decoded.request_id,id);
  assert_eq!(decoded.handler_id,1);
  assert_eq!(decoded.status,cel_wire::ResponseStatus::Ok);
  assert_eq!(decoded.value,WireValue::U64(9));
  assert_eq!(dedup.submit(call(id,1,vec![Value::U64(9)],&code)).unwrap(),
   Admit::Duplicate(Duplicate::Replayed(completed.clone())));
  assert_eq!(dedup.wire_response(&completed).unwrap(),bytes);
  scheduler.shutdown();
 }
 #[test]
 fn internal_fault_reply_is_null_and_carries_no_private_state(){
  let (mut scheduler,_image,dedup)=setup(4,Duration::from_secs(30));
  let id=u128::MAX;
  let fault=Receipt{
   request_id:id,handler_id:1,result:Err(Fault::Arithmetic),
  };
  let bytes=dedup.wire_response(&fault).unwrap();
  let response=cel_wire::response::decode(&bytes).unwrap();
  assert_eq!(response.request_id,id);
  assert_eq!(response.status,cel_wire::ResponseStatus::Internal);
  assert_eq!(response.value,WireValue::Null);
  let wrong=Receipt{
   request_id:id,handler_id:1,
   result:Ok(WireValue::Bool(true)),
  };
  assert!(dedup.wire_response(&wrong).is_err());
  scheduler.shutdown();
 }
 #[test]
 fn conflict_does_not_evict_original_or_mutate_its_arguments(){
  let (mut scheduler,code,dedup)=setup(8,Duration::from_secs(30));
  dedup.submit(call(12,1,vec![Value::U64(9)],&code)).unwrap();
  for altered in [
   call(12,1,vec![Value::U64(10)],&code),
   call(12,2,vec![],&code),
  ]{
   match dedup.submit(altered){
    Err(AdmissionError::Conflict(original))=>assert_eq!(original.request_id,12),
    other=>panic!("expected conflicting duplicate, got {other:?}"),
   }
  }
  assert_eq!(dedup.mailbox_len(),1);
  assert_eq!(receipt(&dedup).result,Ok(WireValue::U64(9)));
  scheduler.shutdown();
 }
 #[test]
 fn bounded_capacity_never_evicts_pending_and_preserves_rejected_calls(){
  let (mut scheduler,code,dedup)=setup(1,Duration::from_secs(30));
  assert_eq!(dedup.submit(call(1,1,vec![Value::U64(1)],&code)).unwrap(),
   Admit::Queued);
  let err=dedup.submit(call(2,1,vec![Value::U64(2)],&code)).unwrap_err();
  match err{
   AdmissionError::Capacity(original)=>{
    assert_eq!(original.request_id,2);
    assert_eq!(original.arguments,vec![Value::U64(2)]);
   }
   _=>panic!("unexpected rejection"),
  }
  assert_eq!(dedup.tracked(),1);
  assert_eq!(receipt(&dedup).result,Ok(WireValue::U64(1)));
  assert_eq!(dedup.tracked(),1);
  assert_eq!(dedup.sweep(),0);
  scheduler.shutdown();
 }
 #[test]
 fn batch_reservation_is_atomic_and_rejects_duplicate_ids_in_batch(){
  let (mut scheduler,code,dedup)=setup(8,Duration::from_secs(30));
  let duplicates=vec![
   call(20,1,vec![Value::U64(1)],&code),
   call(20,1,vec![Value::U64(2)],&code),
  ];
  let err=dedup.submit_batch(duplicates).unwrap_err();
  assert!(matches!(err,BatchAdmissionError::Conflict(_)));
  assert_eq!(dedup.mailbox_len(),0);
  assert_eq!(dedup.tracked(),0);
  let mixed=vec![
   call(21,1,vec![Value::U64(3)],&code),
   call(22,1,vec![Value::Bool(true)],&code),
  ];
  let err=dedup.submit_batch(mixed).unwrap_err();
  assert!(matches!(err,BatchAdmissionError::Invalid(..)));
  assert_eq!(dedup.mailbox_len(),0);
  assert_eq!(dedup.tracked(),0);
  dedup.submit_batch(vec![
   call(21,1,vec![Value::U64(3)],&code),
   call(22,1,vec![Value::U64(4)],&code),
  ]).unwrap();
  assert_eq!(dedup.tracked(),2);
  assert_eq!(dedup.mailbox_len(),2);
  assert_eq!(dedup.submit(call(21,1,vec![Value::U64(3)],&code)).unwrap(),
   Admit::Duplicate(Duplicate::Pending));
  assert!(matches!(
   dedup.submit_batch(vec![
    call(23,1,vec![Value::U64(5)],&code),
    call(21,1,vec![Value::U64(3)],&code),
   ]),Err(BatchAdmissionError::Conflict(_))
  ));
  assert_eq!(dedup.mailbox_len(),2);
  assert_eq!(receipt(&dedup).result,Ok(WireValue::U64(3)));
  assert_eq!(receipt(&dedup).result,Ok(WireValue::U64(7)));
  scheduler.shutdown();
 }
 #[test]
 fn batch_capacity_failure_returns_all_original_messages_without_admission(){
  let (mut scheduler,code,dedup)=setup(2,Duration::from_secs(30));
  let original=vec![
   call(44,1,vec![Value::U64(10)],&code),
   call(45,1,vec![Value::U64(20)],&code),
   call(46,1,vec![Value::U64(30)],&code),
  ];
  let returned=dedup.submit_batch(original).unwrap_err().into_calls();
  assert_eq!(returned.len(),3);
  assert_eq!(returned.iter().map(|c|c.request_id).collect::<Vec<_>>(),
   vec![44,45,46]);
  assert_eq!(dedup.mailbox_len(),0);
  assert_eq!(dedup.tracked(),0);
  scheduler.shutdown();
 }
 #[test]
 fn completed_results_expire_but_expired_pending_requests_are_not_evicted(){
  let (mut scheduler,code,dedup)=setup(1,Duration::from_millis(1));
  dedup.submit(call(7,1,vec![Value::U64(3)],&code)).unwrap();
  thread::sleep(Duration::from_millis(3));
  assert_eq!(dedup.lookup(7),Some(Duplicate::Pending));
  assert_eq!(dedup.tracked(),1);
  receipt(&dedup);
  thread::sleep(Duration::from_millis(3));
  assert_eq!(dedup.sweep(),1);
  assert_eq!(dedup.lookup(7),None);
  scheduler.shutdown();
 }
 #[test]
 fn close_returns_original_queued_requests_and_releases_only_their_ids(){
  let (mut scheduler,code,dedup)=setup(4,Duration::from_secs(30));
  dedup.submit(call(31,1,vec![Value::U64(5)],&code)).unwrap();
  dedup.submit(call(32,2,vec![],&code)).unwrap();
  let old=dedup.close_and_take_pending();
  assert_eq!(old.len(),2);
  assert_eq!(old[0].request_id,31);
  assert_eq!(old[1].request_id,32);
  assert_eq!(dedup.lookup(31),None);
  assert_eq!(dedup.lookup(32),None);
  scheduler.shutdown();
 }
 #[test]
 fn concurrent_same_id_submit_can_only_enqueue_one_handler(){
  let (mut scheduler,code,dedup)=setup(8,Duration::from_secs(30));
  let dedup=Arc::new(dedup);
  let mut joins=Vec::new();
  for _ in 0..16{
   let shared=Arc::clone(&dedup);
   let image=Arc::clone(&code);
   joins.push(thread::spawn(#[allow(clippy::result_large_err)] move||
    shared.submit(call(987,1,vec![Value::U64(42)],&image))
   ));
  }
  let decisions=joins.into_iter().map(|j|j.join().unwrap().unwrap())
   .collect::<Vec<_>>();
  assert_eq!(decisions.iter().filter(|r|**r==Admit::Queued).count(),1);
  assert!(decisions.iter().all(|r|matches!(
   r,Admit::Queued|Admit::Duplicate(Duplicate::Pending)
  )));
  assert_eq!(dedup.mailbox_len(),1);
  assert_eq!(receipt(&dedup).result,Ok(WireValue::U64(42)));
  scheduler.shutdown();
 }
}
