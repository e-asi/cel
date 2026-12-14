//! Bounded nonblocking Host effect dispatch for native Actor awaits.
//!
//! The continuation Actor's scheduler turn only reserves a credit and
//! tries to enqueue work into a dedicated executor. External blocking
//! callbacks NEVER run on the scheduler worker in this profile.
//! Credits track queued/running callbacks; a callback which launches
//! further network I/O must arrange its own request lifetime limits.
use std::collections::HashMap;
use std::panic::{catch_unwind,AssertUnwindSafe};
use std::sync::{Arc,Mutex,MutexGuard};
use cel_async_host::ReplyPort;
use cel_async_vm::AwaitRequest;
use cel_effects_executor::{EffectHandle,SubmitError};
use cel_runtime::ActorId;
use cel_timer::TimerService;
use std::time::{Duration,Instant};
use std::sync::atomic::{AtomicBool,Ordering};

fn lock<T>(m:&Mutex<T>)->MutexGuard<'_,T>{
 m.lock().unwrap_or_else(|error|error.into_inner())
}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum EffectLimitError{InvalidLimit,GlobalFull,ActorFull}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub struct EffectStats{
 pub active:usize,
 pub actors:usize,
 pub max_global:usize,
 pub max_per_actor:usize,
 pub quota_rejected:u64,
 pub executor_rejected:u64,
 pub callback_panicked:u64,
 pub deadline_rejected:u64,
}
struct State{
 global:usize,
 per_actor:HashMap<ActorId,usize>,
 max_global:usize,
 max_per_actor:usize,
 quota_rejected:u64,
 executor_rejected:u64,
 callback_panicked:u64,
 deadline_rejected:u64,
}
#[derive(Clone)]
pub struct EffectAdmission{
 inner:Arc<Mutex<State>>,
}
pub struct EffectPermit{
 inner:Arc<Mutex<State>>,
 actor:ActorId,
}
impl Drop for EffectPermit{
 fn drop(&mut self){
  let mut state=lock(&self.inner);
  if let Some(count)=state.per_actor.get_mut(&self.actor){
   *count-=1;
   if *count==0{state.per_actor.remove(&self.actor);}
   state.global-=1;
  }
 }
}
impl EffectAdmission{
 pub fn new(global:usize,per_actor:usize)->Result<Self,EffectLimitError>{
  if global==0||per_actor==0{return Err(EffectLimitError::InvalidLimit);}
  Ok(Self{inner:Arc::new(Mutex::new(State{
   global:0,per_actor:HashMap::new(),max_global:global,
   max_per_actor:per_actor,quota_rejected:0,
   executor_rejected:0,callback_panicked:0,deadline_rejected:0,
  }))})
 }
 pub fn set_limits(
  &self,global:usize,per_actor:usize
 )->Result<(),EffectLimitError>{
  if global==0||per_actor==0{return Err(EffectLimitError::InvalidLimit);}
  let mut state=lock(&self.inner);
  state.max_global=global;state.max_per_actor=per_actor;
  Ok(())
 }
 pub fn stats(&self)->EffectStats{
  let state=lock(&self.inner);
  EffectStats{
   active:state.global,actors:state.per_actor.len(),
   max_global:state.max_global,max_per_actor:state.max_per_actor,
   quota_rejected:state.quota_rejected,
   executor_rejected:state.executor_rejected,
   callback_panicked:state.callback_panicked,
   deadline_rejected:state.deadline_rejected,
  }
 }
 pub fn reserve(&self,actor:ActorId)->Result<EffectPermit,EffectLimitError>{
  let mut state=lock(&self.inner);
  if state.global>=state.max_global{
   state.quota_rejected=state.quota_rejected.saturating_add(1);
   return Err(EffectLimitError::GlobalFull);
  }
  if state.per_actor.get(&actor).copied().unwrap_or(0)>=state.max_per_actor{
   state.quota_rejected=state.quota_rejected.saturating_add(1);
   return Err(EffectLimitError::ActorFull);
  }
  *state.per_actor.entry(actor).or_default()+=1;
  state.global+=1;
  Ok(EffectPermit{inner:Arc::clone(&self.inner),actor})
 }
 fn executor_rejected(&self){
  let mut state=lock(&self.inner);
  state.executor_rejected=state.executor_rejected.saturating_add(1);
 }
 fn callback_panicked(&self){
  let mut state=lock(&self.inner);
  state.callback_panicked=state.callback_panicked.saturating_add(1);
 }
 fn deadline_rejected(&self){
  let mut state=lock(&self.inner);
  state.deadline_rejected=state.deadline_rejected.saturating_add(1);
 }
 /// Wrap a callback so that the continuation's scheduler turn does no
 /// potentially-blocking work. A submit rejection or panic requests a
 /// cancellation of the WHOLE waiting continuation. Cancellation can
 /// race with a full mailbox; external timeouts are still necessary.
 ///
 /// The permit stays in the queued/running task closure through
 /// the end of callback execution and its captured drop glue.
 pub fn offloaded<F>(
  &self,actor:ActorId,pool:EffectHandle,effect:F
 )->impl Fn(AwaitRequest,ReplyPort)+Send+'static
 where F:Fn(AwaitRequest,ReplyPort)+Send+Sync+'static{
  self.offloaded_inner(actor,pool,None,effect)
 }
 /// Start a deadline at Effect ADMISSION, not at worker dequeue.
 /// The timer belongs to a shared bounded TimerService and sends
 /// the precise request_id timeout to the waiting continuation.
 ///
 /// A successful reply may leave a stale timer event; Frame rejects
 /// it by request ID. Timeouts do NOT preempt a blocking OS call,
 /// so the callback must still use its own socket/provider deadline.
 pub fn offloaded_with_timeout<F>(
  &self,actor:ActorId,pool:EffectHandle,
  timers:Arc<TimerService>,deadline:Duration,effect:F
 )->impl Fn(AwaitRequest,ReplyPort)+Send+'static
 where F:Fn(AwaitRequest,ReplyPort)+Send+Sync+'static{
  self.offloaded_inner(actor,pool,Some((timers,deadline)),effect)
 }
 fn offloaded_inner<F>(
  &self,actor:ActorId,pool:EffectHandle,
  timeout:Option<(Arc<TimerService>,Duration)>,effect:F
 )->impl Fn(AwaitRequest,ReplyPort)+Send+'static
 where F:Fn(AwaitRequest,ReplyPort)+Send+Sync+'static{
  let ledger=self.clone();
  let shared=Arc::new(effect);
  move |request,port|{
   let permit=match ledger.reserve(actor){
    Ok(permit)=>permit,
    Err(_)=>{
     let _=port.cancel();
     return;
    }
   };
   // The deadline starts at scheduler admission, not worker pickup.
   // A worker MUST NOT execute an effect already timed out while
   // queued in the bounded executor. The timer marks the same flag
   // before posting the request-correlated Timeout event.
   let expired=Arc::new(AtomicBool::new(false));
   let (deadline_at,timer_ticket)=if let Some((timers,deadline))=&timeout{
    let at=Instant::now().checked_add(*deadline);
    if deadline.is_zero()||at.is_none(){
     ledger.deadline_rejected();
     let _=port.cancel();
     drop(permit);
     return;
    }
    let request_id=request.request_id;
    match port.schedule_tracked_timeout(
     timers,request_id,*deadline,Arc::clone(&expired)
    ){
     Ok(_)=>(at,true),
     Err(_)=>{
      ledger.deadline_rejected();
      let _=port.cancel();
      drop(permit);
      return;
     }
    }
   }else{(None,false)};
   let callback=Arc::clone(&shared);
   let cancelled=port.clone();
   let rejected_port=port.clone();
   let request_id=request.request_id;
   let counts=ledger.clone();
   let scheduled=pool.try_submit(move||{
    // A saturated worker queue can keep a request waiting beyond its
    // deadline. Refuse to START a now-expired external side effect.
    if expired.load(Ordering::Acquire)||
       deadline_at.is_some_and(|at|Instant::now()>=at){
     let _=port.timeout(request.request_id);
     drop(permit);
     return;
    }
    let outcome=catch_unwind(AssertUnwindSafe(||{
     (*callback)(request,port);
    }));
    let panicked=outcome.is_err();
    // A panic payload may contain callbacks/native destructor glue;
    // release it before the permit and old CodeImage guard.
    drop(outcome);
    if panicked{
     counts.callback_panicked();
     let _=cancelled.cancel();
    }
    drop(permit);
   });
   if matches!(scheduled,Err(SubmitError::Full|SubmitError::Closed)){
    // No external work was accepted; free the timer slot now instead
    // of retaining an unnecessary timeout until its future deadline.
    if timer_ticket{rejected_port.cancel_tracked_timeout(request_id);}
    ledger.executor_rejected();
    let _=rejected_port.cancel();
   }
  }
 }
}
#[cfg(test)]
mod tests{
 use super::*;
 use cel_effects_executor::EffectExecutor;
 use std::sync::mpsc;
 use std::time::Duration;
 #[test]
 fn quotas_count_tasks_and_refund_after_drop(){
  let ledger=EffectAdmission::new(2,1).unwrap();
  let actor=ActorId{slot:1,generation:1};
  let other=ActorId{slot:2,generation:1};
  let one=ledger.reserve(actor).unwrap();
  assert_eq!(ledger.reserve(actor).err(),Some(EffectLimitError::ActorFull));
  let two=ledger.reserve(other).unwrap();
  assert_eq!(ledger.reserve(other).err(),Some(EffectLimitError::GlobalFull));
  assert_eq!(ledger.stats().active,2);
  drop((one,two));
  assert_eq!(ledger.stats().active,0);
  assert_eq!(ledger.stats().actors,0);
 }
 #[test]
 fn parallel_effect_credits_never_exceed_global_or_actor_caps(){
  use std::thread;
  let ledger=EffectAdmission::new(16,4).unwrap();
  let threads=(0u64..4).map(|slot|{
   let credits=ledger.clone();
   thread::spawn(move||{
    let id=ActorId{slot,generation:1};
    (0..4).map(|_|credits.reserve(id).unwrap())
     .collect::<Vec<_>>()
   })
  }).collect::<Vec<_>>();
  let permits=threads.into_iter().flat_map(|join|join.join().unwrap())
   .collect::<Vec<_>>();
  assert_eq!(ledger.stats().active,16);
  assert_eq!(ledger.stats().actors,4);
  assert_eq!(ledger.reserve(ActorId{slot:99,generation:1}).err(),
   Some(EffectLimitError::GlobalFull));
  drop(permits);
  assert_eq!(ledger.stats().active,0);
  assert_eq!(ledger.stats().actors,0);
 }
 #[test]
 fn shrinking_effect_limits_preserves_existing_callback_permits(){
  let ledger=EffectAdmission::new(4,3).unwrap();
  let actor=ActorId{slot:10,generation:2};
  let a=ledger.reserve(actor).unwrap();
  let b=ledger.reserve(actor).unwrap();
  ledger.set_limits(1,1).unwrap();
  assert_eq!(ledger.stats().active,2);
  assert_eq!(ledger.reserve(actor).err(),Some(EffectLimitError::GlobalFull));
  drop((a,b));
  let fresh=ledger.reserve(actor).unwrap();
  assert_eq!(ledger.stats().active,1);
  drop(fresh);
  assert_eq!(ledger.stats().active,0);
  assert_eq!(ledger.set_limits(0,1),Err(EffectLimitError::InvalidLimit));
 }
 #[test]
 fn submitted_work_holds_credit_until_callback_finishes(){
  let ledger=EffectAdmission::new(1,1).unwrap();
  let mut pool=EffectExecutor::new(1,2).unwrap();
  let actor=ActorId{slot:5,generation:1};
  let (start_tx,start_rx)=mpsc::sync_channel(1);
  let (finish_tx,finish_rx)=mpsc::sync_channel(1);
  let permit=ledger.reserve(actor).unwrap();
  pool.handle().try_submit(move||{
   let _permit=permit;
   start_tx.send(()).unwrap();
   finish_rx.recv().unwrap();
  }).unwrap();
  start_rx.recv_timeout(Duration::from_secs(2)).unwrap();
  assert_eq!(ledger.reserve(actor).err(),Some(EffectLimitError::GlobalFull));
  finish_tx.send(()).unwrap();
  pool.shutdown();
  assert_eq!(ledger.stats().active,0);
 }
}
