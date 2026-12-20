//! Administrative custody of the discovery lease and closed handoffs.
//! No VM worker performs registry I/O. Recovery never replays RPC requests.
use std::sync::{Arc,Mutex,Condvar,atomic::{AtomicBool,Ordering}};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread::{self,JoinHandle};
use std::time::{Duration,Instant};
use crate::{cookie::Cookie,manager::NodeManager,rpc};
use crate::node::NodeName;
#[path="node_reconnect.rs"]
mod reconnect;
pub use reconnect::ReconnectConfig;
#[derive(Clone,Debug)]
pub struct DiscoveryRecovery{pub initial:Duration,pub maximum:Duration}
impl Default for DiscoveryRecovery{fn default()->Self{Self{initial:Duration::from_millis(100),maximum:Duration::from_secs(5)}}}
impl DiscoveryRecovery{
 pub fn validate(&self)->Result<(),String>{
  if self.initial<Duration::from_millis(50)||self.maximum<self.initial||self.maximum>Duration::from_secs(60){Err("registration retry must satisfy 50ms <= initial <= maximum <= 60000ms".into())}else{Ok(())}
 }
}
#[derive(Clone,Debug)]
pub struct RegistrationInfo{pub registered:bool,pub generation:Option<u64>,pub attempts:u64,pub recoveries:u64,pub retry_in_ms:u64,pub last_error:Option<&'static str>}
struct State{registered:bool,generation:Option<u64>,attempts:u64,recoveries:u64,next:Option<Instant>,last_error:Option<&'static str>}
struct Shared{stop:AtomicBool,state:Mutex<State>,wake:Condvar}
#[allow(clippy::large_enum_variant)]
enum ControlCommand {
 SetCookie { cookie: Cookie, applied: SyncSender<()> },
 Connect { peer: NodeName, timeout: Duration, reply: SyncSender<Result<bool, String>> },
 Disconnect { peer: NodeName, reply: SyncSender<Result<bool, String>> },
}
#[derive(Clone)]
pub struct NodeControl{shared:Arc<Shared>,controls:SyncSender<ControlCommand>}
impl NodeControl{
 pub fn start_connect_peer(&self,peer:&NodeName,timeout:Duration)->Result<Receiver<Result<bool,String>>,String>{
  let (reply,rx)=mpsc::sync_channel(1);
  match self.controls.try_send(ControlCommand::Connect{peer:peer.clone(),timeout,reply}){
   Ok(())=>{
    {let _guard=self.shared.state.lock().unwrap_or_else(|e|e.into_inner());self.shared.wake.notify_all();}
    Ok(rx)
   }
   Err(mpsc::TrySendError::Full(_))=>Err("node control queue is full".into()),
   Err(mpsc::TrySendError::Disconnected(_))=>Err("node maintenance has stopped".into()),
  }
 }
 pub fn start_disconnect_peer(&self,peer:&NodeName)->Result<Receiver<Result<bool,String>>,String>{
  let (reply,rx)=mpsc::sync_channel(1);
  match self.controls.try_send(ControlCommand::Disconnect{peer:peer.clone(),reply}){
   Ok(())=>{
    {let _guard=self.shared.state.lock().unwrap_or_else(|e|e.into_inner());self.shared.wake.notify_all();}
    Ok(rx)
   }
   Err(mpsc::TrySendError::Full(_))=>Err("node control queue is full".into()),
   Err(mpsc::TrySendError::Disconnected(_))=>Err("node maintenance has stopped".into()),
  }
 }
 pub fn connect_peer(&self,peer:&NodeName,timeout:Duration)->Result<bool,String>{
  let rx=self.start_connect_peer(peer,timeout)?;
  rx.recv().map_err(|_|"node maintenance has stopped".to_string())?
 }
 pub fn disconnect_peer(&self,peer:&NodeName)->Result<bool,String>{
  let rx=self.start_disconnect_peer(peer)?;
  rx.recv().map_err(|_|"node maintenance has stopped".to_string())?
 }
}
pub(super) struct Maintenance{shared:Arc<Shared>,thread:Option<JoinHandle<()>>,controls:SyncSender<ControlCommand>}
/// Read-only registration metrics. This does not hold the discovery lease,
/// manager, maintenance thread or any network operation.
#[derive(Clone)]
pub struct RegistrationObserver{shared:Arc<Shared>}
impl RegistrationObserver{
 pub fn info(&self)->RegistrationInfo{
  let state=self.shared.state.lock().unwrap_or_else(|e|e.into_inner());
  RegistrationInfo{registered:state.registered,generation:state.generation,attempts:state.attempts,recoveries:state.recoveries,retry_in_ms:state.next.map_or(0,|at|at.saturating_duration_since(Instant::now()).as_millis().min(u64::MAX as u128)as u64),last_error:state.last_error}
 }
}
impl Maintenance{
 pub fn start(manager:NodeManager,handle:rpc::Handle,recovery:DiscoveryRecovery,peer:Option<NodeName>,accepting:bool,config:ReconnectConfig)->std::io::Result<Self>{
  let generation=manager.registration().map(|entry|entry.generation);
  let shared=Arc::new(Shared{stop:AtomicBool::new(false),state:Mutex::new(State{registered:generation.is_some(),generation,attempts:0,recoveries:0,next:None,last_error:None}),wake:Condvar::new()});
  let worker=Arc::clone(&shared);
  let (controls,updates)=mpsc::sync_channel(16);
  let reconnect=peer.map(|peer|reconnect::Reconnector::new(peer,accepting,config));
  let thread=thread::Builder::new().name("cel-node-maintenance".into()).spawn(move||run(manager,handle,recovery,worker,reconnect,updates))?;
  Ok(Self{shared,thread:Some(thread),controls})
 }
 pub fn set_cookie(&self,cookie:Cookie)->Result<(),String>{
  let (applied,ack)=mpsc::sync_channel(1);
  self.controls.send(ControlCommand::SetCookie{cookie,applied}).map_err(|_|"node maintenance has stopped")?;
  {let _guard=self.shared.state.lock().unwrap_or_else(|e|e.into_inner());self.shared.wake.notify_all();}
  ack.recv().map_err(|_|"node maintenance has stopped".into())
 }
 pub fn connect_peer(&self,peer:NodeName,timeout:Duration)->Result<bool,String>{
  let (reply,rx)=mpsc::sync_channel(1);
  self.controls.send(ControlCommand::Connect{peer,timeout,reply}).map_err(|_|"node maintenance has stopped")?;
  {let _guard=self.shared.state.lock().unwrap_or_else(|e|e.into_inner());self.shared.wake.notify_all();}
  rx.recv().map_err(|_|"node maintenance has stopped".to_string())?
 }
 pub fn disconnect_peer(&self,peer:NodeName)->Result<bool,String>{
  let (reply,rx)=mpsc::sync_channel(1);
  self.controls.send(ControlCommand::Disconnect{peer,reply}).map_err(|_|"node maintenance has stopped")?;
  {let _guard=self.shared.state.lock().unwrap_or_else(|e|e.into_inner());self.shared.wake.notify_all();}
  rx.recv().map_err(|_|"node maintenance has stopped".to_string())?
 }
 pub fn info(&self)->RegistrationInfo{
  let state=self.shared.state.lock().unwrap_or_else(|e|e.into_inner());
  RegistrationInfo{registered:state.registered,generation:state.generation,attempts:state.attempts,recoveries:state.recoveries,
   retry_in_ms:state.next.map_or(0,|at|at.saturating_duration_since(Instant::now()).as_millis().min(u64::MAX as u128) as u64),last_error:state.last_error}
 }
 pub fn observer(&self)->RegistrationObserver{RegistrationObserver{shared:Arc::clone(&self.shared)}}
 pub fn control(&self)->NodeControl{NodeControl{shared:Arc::clone(&self.shared),controls:self.controls.clone()}}
 pub fn shutdown(&mut self){
  self.shared.stop.store(true,Ordering::Release);
  {let _guard=self.shared.state.lock().unwrap_or_else(|e|e.into_inner());self.shared.wake.notify_all();}
  if let Some(thread)=self.thread.take(){if thread.thread().id()!=thread::current().id(){let _=thread.join();}}
 }
}
impl Drop for Maintenance{fn drop(&mut self){self.shutdown();}}
fn run(mut manager:NodeManager,handle:rpc::Handle,recovery:DiscoveryRecovery,shared:Arc<Shared>,mut reconnect:Option<reconnect::Reconnector>,updates:Receiver<ControlCommand>){
 let mut delay=recovery.initial;
 while !shared.stop.load(Ordering::Acquire){
  while let Ok(command)=updates.try_recv(){
   match command{
    ControlCommand::SetCookie{cookie,applied}=>{
     manager.set_cookie(cookie);
     let _=applied.send(());
    }
    ControlCommand::Disconnect{peer,reply}=>{
     let closed=handle.disconnect_peer(&peer);
     if let Some(node)=manager.connected_nodes(true).into_iter().find(|n|n.identity.name==peer){
      let report=manager.disconnect(&peer,node.connection_id);drop(report);
     }
     let _=reply.send(Ok(closed));
    }
    ControlCommand::Connect{peer,timeout,reply}=>{
     let res=(||{
      if shared.stop.load(Ordering::Acquire){return Err("node maintenance is stopping".into());}
      if let Some(info)=handle.peer_info(&peer){
       if info.connected{return Ok(true);}
      }
      // Cap each maintenance-loop connect attempt so control commands and
      // graceful shutdown cannot be stalled for an arbitrary caller deadline.
      let bounded=timeout.min(Duration::from_secs(5));
      let deadline=Instant::now()+bounded;
      let report=manager.establish_before(&peer,false,deadline);
      for event in report.events{handle.record_connection_failure(event);}
      let node=report.outcome.map_err(|e|e.to_string())?;
      let lease=manager.handoff(&peer,node.connection_id).map_err(|e|e.to_string())?;
      match handle.replace_lease(lease){
       Ok(())=>Ok(true),
       Err(e)=>Err(e.to_string()),
      }
     })();
     let _=reply.send(res);
    }
   }
  }
  // Endpoint publishes the once-only event. Reap the corresponding manager
  // lifecycle without publishing a second copy of the same NodeDown.
  for peer in handle.peer_states(){
   if let Some(reason)=peer.reason{
    if manager.connected_nodes(true).iter().any(|node|node.connection_id==peer.connection_id&&node.identity==peer.peer){
     let report=manager.observe_handoff_closed(&peer.peer.name,peer.connection_id,reason);
     // This is a duplicate control-plane acknowledgement of the already
     // published event; errors cannot reopen or rebind that data session.
     drop(report);
    }
   }
  }
  let observed=manager.registration_alive();
  let alive=matches!(observed,Ok(true));
  let now=Instant::now();
  let retry={
   let mut state=shared.state.lock().unwrap_or_else(|e|e.into_inner());
   if alive{state.registered=true;state.generation=manager.registration().map(|entry|entry.generation);state.next=None;state.last_error=None;delay=recovery.initial;false}
   else{
    state.registered=false;state.generation=None;
    if state.next.is_none(){state.next=Some(now+delay);state.last_error=Some(if observed.is_err(){"lease_error"}else{"lease_closed"});}
    state.next.is_some_and(|at|now>=at)
   }
  };
  if retry&&!shared.stop.load(Ordering::Acquire){
   // Local connect/write/read share one short deadline. No retry can
   // hold shutdown behind the bootstrap's much longer setup timeout.
   let restored=manager.restore_registration(Duration::from_millis(250));
   let mut state=shared.state.lock().unwrap_or_else(|e|e.into_inner());
   state.attempts=state.attempts.saturating_add(1);
   match restored{
    Ok(generation)=>{state.registered=true;state.generation=Some(generation);state.recoveries=state.recoveries.saturating_add(1);state.next=None;state.last_error=None;delay=recovery.initial;},
    Err(error)=>{
     state.registered=false;state.generation=None;state.last_error=Some(match error{
      crate::manager::Error::Discovery(crate::discovery::Error::Remote(crate::discovery::Status::AlreadyRegistered))=>"name_in_use",
      _=>"registration_unavailable",
     });
     delay=delay.saturating_mul(2).min(recovery.maximum);state.next=Some(Instant::now()+delay);
    },
   }
  }
  let registered=shared.state.lock().unwrap_or_else(|e|e.into_inner()).registered;
  if let Some(reconnect)=&mut reconnect{reconnect.maintain(&mut manager,&handle,&shared.stop,registered);}
  let state=shared.state.lock().unwrap_or_else(|e|e.into_inner());
  let _=shared.wake.wait_timeout(state,Duration::from_millis(50)).unwrap_or_else(|e|e.into_inner());
 }
 let report=manager.shutdown();drop(report);
 let mut state=shared.state.lock().unwrap_or_else(|e|e.into_inner());state.registered=false;state.generation=None;state.next=None;
}
