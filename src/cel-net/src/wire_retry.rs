//! A single supervised retry timer for a WHOLE Actor Wire ingress.
//! Prevents one retrying thread/timer per TCP connection. All retries are
//! nonblocking mailbox and bounded reactor-control submissions.
use std::sync::{Arc,Mutex,Condvar};
use std::sync::atomic::{AtomicU64,Ordering};
use std::thread::{self,JoinHandle};
use std::time::Duration;
use crate::wire_ingress::{ShardedWireIngress,WireIngress};

fn lock<T>(mutex:&Mutex<T>)->std::sync::MutexGuard<'_,T>{
 mutex.lock().unwrap_or_else(|e|e.into_inner())
}
struct Control{
 notification:Mutex<Wake>,
 changed:Condvar,
}
struct Wake{pending:bool,stopping:bool}
#[derive(Clone)]
pub struct RetryHandle{
 control:Arc<Control>,
}
impl RetryHandle{
 /// Notify the retry worker after one ingress ReadEvent or a downstream
 /// Actor has consumed an envelope. Safe to call from an Actor worker.
 /// Coalesces arbitrary numbers of notifications to a single wake bit.
 pub fn notify(&self){
  let mut wake=lock(&self.control.notification);
  wake.pending=true;
  self.control.changed.notify_one();
 }
}
#[derive(Default)]
struct Counters{
 attempts:AtomicU64,
 blocked:AtomicU64,
 errors:AtomicU64,
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct RetryStats{
 pub attempts:u64,
 pub blocked:u64,
 pub errors:u64,
}
pub struct WireRetryDriver{
 handle:RetryHandle,
 counters:Arc<Counters>,
 last_error:Arc<Mutex<Option<String>>>,
 worker:Option<JoinHandle<()>>,
}
impl WireRetryDriver{
 /// Own one fixed retry worker per ingress, NOT per connection. When no
 /// session needs a retry it sleeps indefinitely until notify().

 pub fn start_sharded(
  ingress:Arc<ShardedWireIngress>,retry_interval:Duration
 )->Result<Self,&'static str>{
  if retry_interval.is_zero(){return Err("retry interval must be positive");}
  let control=Arc::new(Control{
   notification:Mutex::new(Wake{pending:true,stopping:false}),
   changed:Condvar::new(),
  });
  let counters=Arc::new(Counters::default());
  let last_error=Arc::new(Mutex::new(None));
  let worker_control=Arc::clone(&control);
  let worker_counters=Arc::clone(&counters);
  let worker_error=Arc::clone(&last_error);
  let worker=thread::spawn(move||{
   loop{
    let mut wake=lock(&worker_control.notification);
    while !wake.pending&&!wake.stopping{
     wake=worker_control.changed.wait(wake)
      .unwrap_or_else(|e|e.into_inner());
    }
    if wake.stopping{break;}
    wake.pending=false;
    drop(wake);
    loop{
     let needs_retry=ingress.needs_retry();
     let deadline_delay=ingress.next_timeout_delay();
     if !needs_retry&&deadline_delay.is_none(){break;}
     if needs_retry||deadline_delay.is_some_and(|d|d.is_zero()){
      worker_counters.attempts.fetch_add(1,Ordering::Relaxed);
      match ingress.retry_all(){
       Ok(blocked)=>{
        if blocked>0{worker_counters.blocked.fetch_add(1,Ordering::Relaxed);}
       }
       Err(error)=>{
        worker_counters.errors.fetch_add(1,Ordering::Relaxed);
        *lock(&worker_error)=Some(format!("{error:?}"));
       }
      }
     }
     let after_retry=ingress.needs_retry();
     let after_deadline=ingress.next_timeout_delay();
     if !after_retry&&after_deadline.is_none(){break;}
     let sleep_for=match (after_retry,after_deadline){
      (true,Some(d))=>retry_interval.min(d),
      (true,None)=>retry_interval,
      (false,Some(d))=>d,
      (false,None)=>break,
     };
     let mut wake=lock(&worker_control.notification);
     if wake.stopping{break;}
     if !wake.pending&&!sleep_for.is_zero(){
      let (next,_)=worker_control.changed
       .wait_timeout(wake,sleep_for)
       .unwrap_or_else(|e|e.into_inner());
      wake=next;
     }
     if wake.stopping{break;}
     wake.pending=false;
    }
   }
  });
  Ok(Self{
   handle:RetryHandle{control},
   counters,last_error,worker:Some(worker),
  })
 }

 pub fn start(
  ingress:Arc<Mutex<WireIngress>>,retry_interval:Duration
 )->Result<Self,&'static str>{
  if retry_interval.is_zero(){return Err("retry interval must be positive");}
  let control=Arc::new(Control{
   notification:Mutex::new(Wake{pending:true,stopping:false}),
   changed:Condvar::new(),
  });
  let counters=Arc::new(Counters::default());
  let last_error=Arc::new(Mutex::new(None));
  let worker_control=Arc::clone(&control);
  let worker_counters=Arc::clone(&counters);
  let worker_error=Arc::clone(&last_error);
  let worker=thread::spawn(move||{
   loop{
    let mut wake=lock(&worker_control.notification);
    while !wake.pending&&!wake.stopping{
     wake=worker_control.changed.wait(wake)
      .unwrap_or_else(|e|e.into_inner());
    }
    if wake.stopping{break;}
    wake.pending=false;
    drop(wake);

    loop{
     let (needs_retry,deadline_delay)={
      let ingress=lock(&ingress);
      (ingress.needs_retry(),ingress.next_timeout_delay())
     };
     if !needs_retry&&deadline_delay.is_none(){break;}
     if needs_retry||deadline_delay.is_some_and(|d|d.is_zero()){
      worker_counters.attempts.fetch_add(1,Ordering::Relaxed);
      let outcome={
       let mut ingress=lock(&ingress);
       ingress.retry_all()
      };
      match outcome{
       Ok(blocked)=>{
        if blocked>0{worker_counters.blocked.fetch_add(1,Ordering::Relaxed);}
       }
       Err(error)=>{
        worker_counters.errors.fetch_add(1,Ordering::Relaxed);
        *lock(&worker_error)=Some(format!("{error:?}"));
       }
      }
     }
     let (after_retry,after_deadline)={
      let ingress=lock(&ingress);
      (ingress.needs_retry(),ingress.next_timeout_delay())
     };
     let delay=match (after_retry,after_deadline){
      (true,Some(deadline))=>retry_interval.min(deadline),
      (true,None)=>retry_interval,
      (false,Some(deadline))=>deadline,
      (false,None)=>break,
     };
     let mut wake=lock(&worker_control.notification);
     if wake.stopping{break;}
     if wake.pending{
      wake.pending=false;
      drop(wake);
      continue;
     }
     let (mut wake,_)=worker_control.changed.wait_timeout(wake,delay)
      .unwrap_or_else(|e|e.into_inner());
     if wake.stopping{break;}
     wake.pending=false;
     drop(wake);
    }
    if lock(&worker_control.notification).stopping{break;}
   }
  });
  Ok(Self{
   handle:RetryHandle{control},counters,last_error,
   worker:Some(worker),
  })
 }
 pub fn handle(&self)->RetryHandle{self.handle.clone()}
 pub fn stats(&self)->RetryStats{
  RetryStats{
   attempts:self.counters.attempts.load(Ordering::Relaxed),
   blocked:self.counters.blocked.load(Ordering::Relaxed),
   errors:self.counters.errors.load(Ordering::Relaxed),
  }
 }
 pub fn last_error(&self)->Option<String>{lock(&self.last_error).clone()}
 /// Stop and join. Use outside the Actor scheduler; the retry worker
 /// may be acquiring the ingress lock when shutdown begins.
 pub fn shutdown(&mut self){
  {
   let mut wake=lock(&self.handle.control.notification);
   wake.stopping=true;
   self.handle.control.changed.notify_all();
  }
  if let Some(worker)=self.worker.take(){let _=worker.join();}
 }
}
impl Drop for WireRetryDriver{
 fn drop(&mut self){self.shutdown();}
}
#[cfg(test)]
mod tests{
 use super::*;
 
 use cel_runtime::{Runtime,ActorDecision};
 use crate::read_reactor::{ReadEvent,TcpReadReactor};
 use cel_wire::WireEnvelope;
 #[test]
 fn idle_driver_sleeps_and_shutdown_does_not_depend_on_network_activity(){
  let runtime=Runtime::new(2,8).unwrap();
  let target=runtime.spawn(8,|_wire:WireEnvelope,_|ActorDecision::Continue).unwrap();
  let read_actor=runtime.spawn(8,|_read:ReadEvent,_|ActorDecision::Continue).unwrap();
  let mut server=TcpReadReactor::bind_credit_controlled(
   "127.0.0.1:0",read_actor,2,1024,8
  ).unwrap();
  let ingress=Arc::new(Mutex::new(
   WireIngress::new(server.handle(),target,2,8).unwrap()
  ));
  let mut driver=WireRetryDriver::start(ingress,Duration::from_millis(10)).unwrap();
  driver.handle().notify();
  std::thread::sleep(Duration::from_millis(35));
  assert_eq!(driver.stats().attempts,0);
  driver.shutdown();
  server.shutdown();
 }
 #[test]
 fn notifies_can_be_coalesced_without_unbounded_queue_growth(){
  let runtime=Runtime::new(1,8).unwrap();
  let target=runtime.spawn(8,|_wire:WireEnvelope,_|ActorDecision::Continue).unwrap();
  let read_actor=runtime.spawn(8,|_read:ReadEvent,_|ActorDecision::Continue).unwrap();
  let mut server=TcpReadReactor::bind_credit_controlled(
   "127.0.0.1:0",read_actor,2,1024,8
  ).unwrap();
  let ingress=Arc::new(Mutex::new(
   WireIngress::new(server.handle(),target,2,8).unwrap()
  ));
  let mut driver=WireRetryDriver::start(ingress,Duration::from_millis(5)).unwrap();
  for _ in 0..10000{driver.handle().notify();}
  driver.shutdown();
  server.shutdown();
 }
}
