//! Host-polled durable TCP service. Composes the existing network
//! accept/read reactor, a bounded RoutedWireInbox, the durable Actor
//! execution pump and same-connection CELRESP1 writes. No Worker ever
//! blocks waiting on disk, a socket receipt or a guest continuation.
//!
//! Transport is NOT authenticated: loopback is the safe default. A
//! publicly reachable deployment needs an independently enforced
//! peer-identity, authorization, TLS and durable ActorKey mapping.
use std::io;
use std::net::{SocketAddr,ToSocketAddrs};
use std::sync::Arc;
use cel_runtime::Runtime;
use cel_net::wire_service::{ActorWireServer,InboundLimits};
use cel_net::routed_inbox::RoutedWireInbox;
use cel_net::wire_routed::RoutedWire;
use cel_async_vm::AwaitRequest;
use cel_async_host::ReplyPort;
use super::{
 DurableActorRoutePump,DurableTcpBridge,TcpIngressReject,TcpAdmission,
 TcpCompletion,DurableIngressError,
};

#[derive(Clone,Copy,Debug,Default,PartialEq,Eq)]
pub struct DurableTcpStats{
 pub admitted:u64,
 pub replayed:u64,
 pub uncertain:u64,
 pub rejected:u64,
 pub capacity_deferrals:u64,
 pub completed:u64,
 pub tcp_write_retries:u64,
}
pub enum DurableTcpEvent{
 /// An admission, replay attempt or definite unresolved request.
 Admission(TcpAdmission),
 /// A response was durably committed before being passed to Mio.
 Completion(TcpCompletion),
 /// An invalid/mismatched request has NOT been automatically retried.
 /// The original same-connection reply capability remains available.
 Rejected(TcpIngressReject),
}
/// The Host owns at most one extra request whose durable pump is full.
/// WireIngress and RoutedWireInbox provide independent count+byte bounds,
/// so saturated output does not silently drop already accepted requests.
pub struct DurableTcpService<'a,F>
where F:Fn(AwaitRequest,ReplyPort)+Send+Sync+'static{
 server:ActorWireServer,
 inbox:Arc<RoutedWireInbox>,
 bridge:DurableTcpBridge<'a,F>,
 held:Option<RoutedWire>,
 stats:DurableTcpStats,
}
impl<'a,F> DurableTcpService<'a,F>
where F:Fn(AwaitRequest,ReplyPort)+Send+Sync+'static{
 /// Starts a real nonblocking TCP listener ONLY after the routed
 /// inbox, retry driver and ReadEvent handler are fully published.
 /// Public binding is rejected unless InboundLimits explicitly opts
 /// in to UNAUDITED unauthenticated remote plaintext.
 pub fn bind<A:ToSocketAddrs>(
  runtime:&Runtime,address:A,limits:InboundLimits,
  pump:DurableActorRoutePump<'a,F>,
  inbox_messages:usize,inbox_bytes:usize,
 )->io::Result<Self>{
  let inbox=Arc::new(RoutedWireInbox::new(inbox_messages,inbox_bytes)
   .map_err(|e|io::Error::new(io::ErrorKind::InvalidInput,e))?);
  let server=ActorWireServer::bind_routed_inbox(
   runtime,address,Arc::clone(&inbox),limits
  )?;
  Ok(Self{
   server,inbox,bridge:DurableTcpBridge::new(pump),
   held:None,stats:DurableTcpStats::default()
  })
 }
 pub fn local_addr(&self)->SocketAddr{self.server.local_addr()}
 pub fn ingress_queued(&self)->usize{self.inbox.active()}
 pub fn ingress_queued_bytes(&self)->usize{self.inbox.queued_bytes()}
 pub fn active_execution(&self)->usize{self.bridge.pending()}
 pub fn blocked_on_execution_capacity(&self)->bool{self.held.is_some()}
 pub fn last_network_error(&self)->Option<String>{self.server.last_error()}
 pub fn stats(&self)->DurableTcpStats{self.stats}
 /// Poll completed durable results FIRST to free execution capacity;
 /// then admit at most max_admissions new requests in FIFO order.
 /// An ActorMailbox Full error retains its original message in held,
 /// and halts intake without confusing a safe capacity retry with an
 /// already-logged uncertain Effect. SendReceipt is never waited on.
 pub fn poll(
  &mut self,max_completions:usize,max_admissions:usize
 )->Vec<DurableTcpEvent>{
  let mut events=Vec::new();
  for completed in self.bridge.poll(max_completions){
   match &completed{
    TcpCompletion::Replied{write,..}=>{
     self.stats.completed=self.stats.completed.saturating_add(1);
     if matches!(write,super::TcpWrite::Retry{..}){
      self.stats.tcp_write_retries=self.stats.tcp_write_retries.saturating_add(1);
     }
    }
    TcpCompletion::Uncertain{..}=>{
     self.stats.uncertain=self.stats.uncertain.saturating_add(1);
    }
   }
   events.push(DurableTcpEvent::Completion(completed));
  }
  for _ in 0..max_admissions{
   let routed=match self.held.take().or_else(||self.inbox.pop()){
    Some(routed)=>routed,
    None=>break,
   };
   match self.bridge.admit(routed){
    Ok(admission)=>{
     match &admission{
      TcpAdmission::Admitted{..}=>{
       self.stats.admitted=self.stats.admitted.saturating_add(1);
      }
      TcpAdmission::Replay{write,..}=>{
       self.stats.replayed=self.stats.replayed.saturating_add(1);
       if matches!(write,super::TcpWrite::Retry{..}){
        self.stats.tcp_write_retries=self.stats.tcp_write_retries.saturating_add(1);
       }
      }
      TcpAdmission::Uncertain{..}=>{
       self.stats.uncertain=self.stats.uncertain.saturating_add(1);
      }
     }
     events.push(DurableTcpEvent::Admission(admission));
    },
    Err(rejected)=>{
     if matches!(&rejected.reason,DurableIngressError::Full){
      // Exactly one owned request is retained; it has not crossed
      // the dispatch intent boundary and is safe to try again.
      self.held=Some(rejected.original);
      self.stats.capacity_deferrals=self.stats.capacity_deferrals.saturating_add(1);
      break;
     }
     self.stats.rejected=self.stats.rejected.saturating_add(1);
     events.push(DurableTcpEvent::Rejected(rejected));
    }
   }
  }
  events
 }
 pub fn bridge(&self)->&DurableTcpBridge<'a,F>{&self.bridge}
 /// Stop network reads/accepts, close the ingress FIFO, then discard
 /// only this unjournaled held request. Already durable in-flight
 /// operations still belong to the pump and may need reconciliation.
 pub fn shutdown(&mut self){
  self.server.shutdown();
  self.held.take();
 }
}
impl<'a,F> Drop for DurableTcpService<'a,F>
where F:Fn(AwaitRequest,ReplyPort)+Send+Sync+'static{
 fn drop(&mut self){self.shutdown();}
}

#[cfg(test)]
mod tests{
 use super::*;
 use std::collections::{BTreeMap,HashMap};
 use std::io::{Read,Write};
 use std::net::TcpStream;
 use std::sync::atomic::{AtomicUsize,Ordering};
 use std::time::{Duration,Instant,SystemTime,UNIX_EPOCH};
 use ed25519_dalek::SigningKey;
 use cel_app::{GuestProgram,spawn};
 use cel_code_lifetime::CodeImage;
 use cel_inbox::{ActorKey,DurableInbox};
 use cel_effects_executor::EffectExecutor;
 use cel_schema::{Field,Kind,Schema,Value};
 use cel_timer::TimerService;
 use cel_wire::{WireEnvelope,ResponseStatus};
 use super::super::{
  ReleaseManager,Prepared,ReleaseInfo,DurableWireGate,lock,TcpWrite,
 };
 fn read_reply(stream:&mut TcpStream)->Vec<u8>{
  let mut prefix=[0u8;4];
  stream.read_exact(&mut prefix).unwrap();
  let size=u32::from_le_bytes(prefix) as usize;
  assert!(size<=cel_wire::MAX_FRAME);
  let mut packet=vec![0u8;size];
  stream.read_exact(&mut packet).unwrap();packet
 }
 #[test]
 fn real_loopback_tcp_executes_once_then_replays_identical_durable_response(){
  let nonce=SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
  let root=std::env::temp_dir().join(format!(
   "cel-durable-tcp-{}-{nonce}",std::process::id()
  ));
  std::fs::create_dir_all(&root).unwrap();
  let releases=ReleaseManager::open(&root,HashMap::from([
   ("test".into(),SigningKey::from_bytes(&[87u8;32]).verifying_key())
  ]),"x86_64-unknown-linux-gnu".into(),0,4).unwrap();
  let schema=Schema{type_id:773,version:1,fields:vec![Field{
   id:1,name:"total".into(),kind:Kind::U64,
   default:Some(Value::U64(0))
  }]};
  let release_id=[71u8;32];
  let code=Arc::new(CodeImage::new(71,release_id,1,()));
  releases.lifetimes.register(Arc::clone(&code)).unwrap();
  let calls=Arc::new(AtomicUsize::new(0));
  let invoked=Arc::clone(&calls);
  let program=Arc::new(GuestProgram::new(
   Arc::clone(&code),schema.clone(),move|_,_,_|{
    invoked.fetch_add(1,Ordering::Relaxed);
    Ok(Value::U64(844))
   }
  ).unwrap());
  let runtime=Runtime::new(2,8).unwrap();
  let actor=spawn(&runtime,8,Arc::clone(&program),
   Value::Record(BTreeMap::new())).unwrap();
  releases.wire_registry.register(773,9,Schema{
   type_id:773,version:1,fields:vec![Field{
    id:1,name:"arg".into(),kind:Kind::U64,default:None
   }]
  }).unwrap();
  {
   let mut state=lock(&releases.state);
   state.active=Some(release_id);
   state.images.insert(release_id,Prepared{
   catalog:None,
    info:ReleaseInfo{release_id,version:71,release_counter:1,
     state_schema:1,active:true},
    code,program,async_contract:None,async_patch:None,migration_source:None
   });
  }
  let gate=DurableWireGate::new(Arc::new(
   DurableInbox::open(&root.join("requests.journal")).unwrap()
  ),ActorKey{durable_id:8500,incarnation:1}).unwrap();
  let mut effects=EffectExecutor::new(1,2).unwrap();
  let pump=DurableActorRoutePump::new(
   releases.bind_actor(&actor),gate,&runtime,effects.handle(),
   Arc::new(TimerService::start(8)),|_,_|{},4,
   Duration::from_secs(3),4,8
  ).unwrap();
  let mut service=DurableTcpService::bind(
   &runtime,"127.0.0.1:0",InboundLimits::default(),
   pump,4,2*cel_wire::MAX_FRAME
  ).unwrap();
  let wire=WireEnvelope{
   actor_type_id:773,schema_version:1,handler_id:9,
   request_id:0x1234_5678_9abc_def0_1234_5678_9abc_def0,
   arguments:Value::Record(BTreeMap::from([(1,Value::U64(25))]))
  };
  let mut frame=(cel_wire::encode(&wire).unwrap().len() as u32)
   .to_le_bytes().to_vec();
  frame.extend_from_slice(&cel_wire::encode(&wire).unwrap());

  let mut first=TcpStream::connect(service.local_addr()).unwrap();
  first.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
  first.write_all(&frame).unwrap();
  let deadline=Instant::now()+Duration::from_secs(3);
  let mut wrote=false;
  while !wrote{
   for event in service.poll(8,8){
    if let DurableTcpEvent::Completion(
     TcpCompletion::Replied{request_id,write}
    )=event{
     assert_eq!(request_id,wire.request_id);
     match write{
      TcpWrite::Queued(receipt)=>assert!(receipt.wait(Duration::from_secs(2))
       .unwrap().is_ok()),
      TcpWrite::Retry{reason,..}=>panic!("unexpected TCP write refusal: {reason:?}"),
     }
     wrote=true;
    }
   }
   assert!(Instant::now()<deadline,"first durable reply timed out");
   std::thread::yield_now();
  }
  let original=read_reply(&mut first);
  let response=cel_wire::response::decode(&original).unwrap();
  assert_eq!(response.status,ResponseStatus::Ok);
  assert_eq!(response.request_id,wire.request_id);
  assert_eq!(response.value,Value::U64(844));
  assert_eq!(calls.load(Ordering::Relaxed),1);

  // A fresh TCP connection repeats the identical canonical request.
  // The journal must replay exactly the same signed-release response
  // without invoking the native Actor handler for a second time.
  let mut second=TcpStream::connect(service.local_addr()).unwrap();
  second.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
  second.write_all(&frame).unwrap();
  let deadline=Instant::now()+Duration::from_secs(3);
  let mut replayed=false;
  while !replayed{
   for event in service.poll(8,8){
    if let DurableTcpEvent::Admission(
     TcpAdmission::Replay{request_id,write}
    )=event{
     assert_eq!(request_id,wire.request_id);
     match write{
      TcpWrite::Queued(receipt)=>assert!(receipt.wait(Duration::from_secs(2))
       .unwrap().is_ok()),
      TcpWrite::Retry{reason,..}=>panic!("unexpected replay write refusal: {reason:?}"),
     }
     replayed=true;
    }
   }
   assert!(Instant::now()<deadline,"committed TCP replay timed out");
   std::thread::yield_now();
  }
  assert_eq!(read_reply(&mut second),original);
  assert_eq!(calls.load(Ordering::Relaxed),1);
  let stats=service.stats();
  assert_eq!(stats.admitted,1);
  assert_eq!(stats.completed,1);
  assert_eq!(stats.replayed,1);
  assert_eq!(stats.tcp_write_retries,0);
  service.shutdown();
  drop(service);
  effects.shutdown();
  drop((first,second,actor,runtime,releases));
  let _=std::fs::remove_dir_all(root);
 }
}
