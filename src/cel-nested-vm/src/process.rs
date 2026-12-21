//! Per-service startup arguments and cooperative shutdown notifications.
//! The existing timer thread sweeps waits; no worker blocks on a signal.
use std::{collections::VecDeque,fmt,sync::{Arc,Mutex,atomic::{AtomicBool,Ordering}}};
use celc_async_mir::builtins;
use celc_mir::sum_layout::{Value,ValueShape};
use crate::{Fault,scheduled_actor::{Effect,Reply},wait_registry::WaitError};

#[expect(clippy::large_enum_variant)] // Inline custody avoids an allocation per suspended effect.
enum Pending{Wait(Effect),Ready(Reply)}
fn publish(pending:&mut VecDeque<Pending>,reply:Reply){
 if let Err((WaitError::BufferFull,reply))=reply.try_deliver(){
  pending.push_back(Pending::Ready(reply));
 }
}
struct Inner{start:std::time::Instant,arguments:Vec<String>,shutdown:Arc<AtomicBool>,signal:Option<Arc<AtomicBool>>,pending:Mutex<VecDeque<Pending>>}
/// Shared startup arguments, monotonic clock origin, and cooperative shutdown state.
#[derive(Clone)]
pub struct Context(Arc<Inner>);
impl fmt::Debug for Context{fn fmt(&self,f:&mut fmt::Formatter<'_>)->fmt::Result{f.debug_struct("ProcessContext").field("argument_count",&self.0.arguments.len()).field("shutdown",&self.requested()).finish()}}
impl Default for Context{fn default()->Self{Self::new(Vec::new(),Arc::new(AtomicBool::new(false))).unwrap()}}
impl Context{
 pub(crate) fn uptime(&self)->std::time::Duration{self.0.start.elapsed()}
 /// Create a context using a host shutdown flag. Accepts up to 128 arguments,
 /// each at most 4096 bytes and 64 KiB in total, with no NUL bytes.
 pub fn new(arguments:Vec<String>,shutdown:Arc<AtomicBool>)->Result<Self,String>{
  if arguments.iter().any(|s|s.contains('\0')){return Err("startup arguments must not contain NUL bytes".into());}
  Ok(Self(Arc::new(Inner{start:std::time::Instant::now(),arguments,shutdown,signal:None,pending:Mutex::new(VecDeque::new())})))
 }
 /// Construct a fresh service context with an additional host notification.
 /// Startup data and the original host shutdown flag are preserved.
 pub fn with_shutdown_signal(&self,signal:Arc<AtomicBool>)->Self{
  Self(Arc::new(Inner{start:self.0.start,arguments:self.0.arguments.clone(),shutdown:Arc::clone(&self.0.shutdown),signal:Some(signal),pending:Mutex::new(VecDeque::new())}))
 }
 /// Borrow the startup arguments snapshot.
 pub fn arguments(&self)->&[String]{&self.0.arguments}
 /// Read the host shutdown flag and the optional signal flag.
 pub fn requested(&self)->bool{self.0.shutdown.load(Ordering::Acquire)||self.0.signal.as_ref().is_some_and(|flag|flag.load(Ordering::Acquire))}
 /// Set the shutdown flag. Returns true if the context was still running
 /// and this call was the first to set the host flag.
 pub fn request_shutdown(&self)->bool{let requested=self.requested();let previous=self.0.shutdown.swap(true,Ordering::AcqRel);!requested&&!previous}
 pub(crate) fn submit(&self,mut effect:Effect)->Result<bool,Fault>{
  let request=effect.request();
  let output=match request.callee.as_str(){
   builtins::MONOTONIC_MS|builtins::MONOTONIC_US|builtins::MONOTONIC_NS=>Some(ValueShape::U64),
   builtins::UNIX_MS=>Some(ValueShape::I64),
   builtins::PROCESS_ARGS=>Some(ValueShape::Vector(Box::new(ValueShape::HeapText))),
   builtins::SHUTDOWN_REQUESTED|builtins::REQUEST_SHUTDOWN=>Some(ValueShape::Bool),
   builtins::WAIT_SHUTDOWN=>None,_=>return Err(Fault::InvalidValue("unknown process operation".into())),
  };
  if !request.arguments.is_empty()||request.result_shape.as_deref()!=output.as_ref(){return Err(Fault::InvalidValue("process operation signature mismatch".into()));}
  let immediate=matches!(request.callee.as_str(),builtins::MONOTONIC_MS|builtins::MONOTONIC_US|builtins::MONOTONIC_NS|builtins::UNIX_MS|builtins::SHUTDOWN_REQUESTED|builtins::REQUEST_SHUTDOWN);
  let mut pending=crate::lock(&self.0.pending);
  if !effect.begin_submission(){return Err(Fault::Cancelled);}
  let value=match effect.request().callee.as_str(){
   builtins::UNIX_MS => {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = match SystemTime::now().duration_since(UNIX_EPOCH) {
     Ok(elapsed) => elapsed.as_nanos() as i128,
     Err(before) => -(before.duration().as_nanos() as i128),
    };
    Some(Value::I64(nanos.div_euclid(1_000_000).clamp(i64::MIN.into(),i64::MAX.into()) as i64))
   }
   builtins::MONOTONIC_US=>Some(Value::U64(self.0.start.elapsed().as_micros().min(u128::from(u64::MAX)) as u64)),
   builtins::MONOTONIC_NS=>Some(Value::U64(self.0.start.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64)),
   builtins::MONOTONIC_MS=>Some(Value::U64(self.0.start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64)),
   builtins::WAIT_SHUTDOWN if !self.requested()=>{pending.push_back(Pending::Wait(effect));return Ok(true);},
   builtins::WAIT_SHUTDOWN=>None,
   builtins::REQUEST_SHUTDOWN=>Some(Value::Bool(self.request_shutdown())),
   builtins::SHUTDOWN_REQUESTED=>Some(Value::Bool(self.requested())),
   _=>Some(Value::Vector{elements:self.0.arguments.iter().cloned().map(Value::Text).collect(),capacity:self.0.arguments.len()}),
  };
  match effect.encode_result(value){
   // Parked shutdown waits do not delay the clock, but already queued
   // replies keep their place when the reply budget is under pressure.
   Ok(reply) if immediate&&!pending.iter().any(|item|matches!(item,Pending::Ready(_)))=>publish(&mut pending,reply),
   Ok(reply)=>pending.push_back(Pending::Ready(reply)),
   Err((fault,effect,_))=>{effect.fail(fault.clone());return Err(fault);},
  }
  Ok(!pending.is_empty())
 }
 pub(crate) fn poll(&self)->bool{
  let mut pending=crate::lock(&self.0.pending);
  for _ in 0..pending.len(){
   let entry=pending.pop_front().unwrap();
   let reply=match entry{
    Pending::Wait(effect)=>{
     if !effect.is_pending(){continue;}
     if !self.requested(){pending.push_back(Pending::Wait(effect));continue;}
     match effect.encode_result(None){Ok(reply)=>reply,Err((fault,effect,_))=>{effect.fail(fault);continue;} }
    },
    Pending::Ready(reply)=>reply,
   };
   publish(&mut pending,reply);
  }
  !pending.is_empty()
 }
}
