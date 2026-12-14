//! A complete source-level Host-managed inbound Actor Wire TCP service.
//! All sockets are owned by one Mio read reactor; a single bounded retry
//! worker serves all connections. Listener admission is gated until the
//! Actor route is fully initialized, avoiding a startup publication race.
use std::io;
use std::net::{SocketAddr,ToSocketAddrs};
use std::sync::{Arc,Mutex,MutexGuard};
use std::time::Duration;
use cel_app::VersionedActorRef;
use cel_runtime::{ActorDecision,ActorRef,Runtime};
use cel_wire::{WireEnvelope,WireRegistry};
use crate::read_reactor::{ReadEvent,ReadHandle,TcpReadReactor};
use crate::wire_ingress::WireIngress;
use crate::wire_routed::RoutedWire;
use crate::routed_inbox::RoutedWireInbox;
use crate::wire_response::WireResponseRegistry;
use crate::wire_retry::{RetryHandle,RetryStats,WireRetryDriver};

fn lock<T>(mutex:&Mutex<T>)->MutexGuard<'_,T>{
 mutex.lock().unwrap_or_else(|e|e.into_inner())
}
#[derive(Clone,Copy,Debug)]
pub struct InboundLimits{
 pub max_connections:usize,
 pub max_connections_per_ip:usize,
 pub max_read_chunk:usize,
 pub reactor_commands:usize,
 pub read_actor_mailbox:usize,
 pub max_pending_frames:usize,
 pub max_pending_bytes_per_connection:usize,
 pub max_pending_bytes_total:usize,
 pub max_incomplete_bytes_total:usize,
 /// Plain Wire SHA256 is not authentication. Explicitly opt in to
 /// binding a publicly reachable address before TLS is implemented.
 pub allow_unauthenticated_remote:bool,
 pub retry_interval:Duration,
 pub partial_frame_timeout:Duration,
 pub first_frame_timeout:Duration,
}
impl Default for InboundLimits{
 fn default()->Self{Self{
  max_connections:65_536,
  max_connections_per_ip:65_536,
  max_read_chunk:16*1024,
  reactor_commands:2048,
  read_actor_mailbox:4096,
  max_pending_frames:1024,
  max_pending_bytes_per_connection:2*cel_wire::MAX_FRAME,
  max_pending_bytes_total:32*cel_wire::MAX_FRAME,
  max_incomplete_bytes_total:16*cel_wire::MAX_FRAME,
  allow_unauthenticated_remote:false,
  retry_interval:Duration::from_millis(20),
  partial_frame_timeout:Duration::from_secs(10),
  first_frame_timeout:Duration::from_secs(15),
 }}
}
enum Target{
 Mailbox(ActorRef<WireEnvelope>),
 Routed(ActorRef<RoutedWire>),
 RoutedInbox(Arc<RoutedWireInbox>),
 Versioned(VersionedActorRef,Arc<WireRegistry>),
 VersionedRouted(VersionedActorRef,Arc<WireRegistry>,Arc<WireResponseRegistry>),
}
struct Route{
 ingress:Arc<Mutex<WireIngress>>,
 notify:RetryHandle,
}
pub struct ActorWireServer{
 reader:ActorRef<ReadEvent>,
 reactor:TcpReadReactor,
 retry:WireRetryDriver,
 ingress:Arc<Mutex<WireIngress>>,
 last_ingress_error:Arc<Mutex<Option<String>>>,
 host_inbox:Option<Arc<RoutedWireInbox>>,
}
impl ActorWireServer{
 /// Source Actor adapter for low-level Wire messages.
 pub fn bind_mailbox<A:ToSocketAddrs>(
  runtime:&Runtime,address:A,target:ActorRef<WireEnvelope>,limits:InboundLimits
 )->io::Result<Self>{
  Self::bind_inner(runtime,address,Target::Mailbox(target),limits)
 }
 /// Route an inbound Actor request with a per-message same-connection
 /// reply capability. The Actor never touches raw socket descriptors.
 pub fn bind_routed<A:ToSocketAddrs>(
  runtime:&Runtime,address:A,target:ActorRef<RoutedWire>,limits:InboundLimits
 )->io::Result<Self>{
  Self::bind_inner(runtime,address,Target::Routed(target),limits)
 }
 /// Bind the existing Mio listener directly to a bounded Host-owned
 /// intake FIFO. Unlike bind_routed, no Guest/Actor handler runs on
 /// ingress; a Host control loop drains the inbox and drives the
 /// durable route pump. TCP read credits pause while the FIFO is full.
 pub fn bind_routed_inbox<A:ToSocketAddrs>(
  runtime:&Runtime,address:A,inbox:Arc<RoutedWireInbox>,
  limits:InboundLimits
 )->io::Result<Self>{
  if inbox.is_closed(){
   return Err(io::Error::new(io::ErrorKind::BrokenPipe,
    "Host RoutedWireInbox already closed"));
  }
  Self::bind_inner(runtime,address,Target::RoutedInbox(inbox),limits)
 }
 /// Hot-upgradable destination: WireRegistry adapts arguments INSIDE
 /// the receiving Actor's message turn, serialized against migrations.
 pub fn bind_versioned<A:ToSocketAddrs>(
  runtime:&Runtime,address:A,target:VersionedActorRef,
  registry:Arc<WireRegistry>,limits:InboundLimits
 )->io::Result<Self>{
  Self::bind_inner(runtime,address,Target::Versioned(target,registry),limits)
 }
 /// Invoke a hot-upgradable Actor and return a correlated reply to
 /// the original client without blocking any Actor on recv_timeout.
 pub fn bind_versioned_routed<A:ToSocketAddrs>(
  runtime:&Runtime,address:A,target:VersionedActorRef,
  registry:Arc<WireRegistry>,limits:InboundLimits
 )->io::Result<Self>{
  Self::bind_versioned_routed_with_responses(
   runtime,address,target,registry,Arc::new(WireResponseRegistry::new()),limits
  )
 }
 /// Require explicit response migration when an Actor executes a newer
 /// schema than the requesting client.
 pub fn bind_versioned_routed_with_responses<A:ToSocketAddrs>(
  runtime:&Runtime,address:A,target:VersionedActorRef,
  registry:Arc<WireRegistry>,responses:Arc<WireResponseRegistry>,
  limits:InboundLimits
 )->io::Result<Self>{
  Self::bind_inner(runtime,address,
   Target::VersionedRouted(target,registry,responses),limits)
 }
 fn bind_inner<A:ToSocketAddrs>(
  runtime:&Runtime,address:A,target:Target,limits:InboundLimits
 )->io::Result<Self>{
  if limits.max_connections==0||limits.max_connections_per_ip==0||
   limits.max_read_chunk==0||
   limits.max_read_chunk>64*1024||limits.reactor_commands==0||
   limits.read_actor_mailbox==0||limits.max_pending_frames==0||
   limits.max_pending_bytes_per_connection==0||
   limits.max_pending_bytes_total<limits.max_pending_bytes_per_connection||
   limits.max_incomplete_bytes_total==0||
   limits.retry_interval.is_zero()||limits.partial_frame_timeout.is_zero()||
   limits.first_frame_timeout.is_zero(){
   return Err(io::Error::new(io::ErrorKind::InvalidInput,"invalid Actor Wire inbound limits"));
  }
  let bind_addr=address.to_socket_addrs()?.next().ok_or_else(||
   io::Error::new(io::ErrorKind::InvalidInput,"no resolved Wire bind address")
  )?;
  if !bind_addr.ip().is_loopback()&&!limits.allow_unauthenticated_remote{
   return Err(io::Error::new(io::ErrorKind::PermissionDenied,
    "cel Wire is unauthenticated plaintext; remote binding requires explicit opt-in"));
  }
  let host_inbox=match &target{
   Target::RoutedInbox(inbox)=>Some(Arc::clone(inbox)),
   _=>None,
  };
  let published=Arc::new(Mutex::new(None::<Route>));
  let capture=Arc::clone(&published);
  let last_ingress_error=Arc::new(Mutex::new(None));
  let diagnostics=Arc::clone(&last_ingress_error);
  let reader=runtime.spawn(limits.read_actor_mailbox,move|event:ReadEvent,_|{
   let published={
    let state=lock(&capture);
    state.as_ref().map(|route|(
     Arc::clone(&route.ingress),route.notify.clone()
    ))
   };
   let Some((ingress,retry))=published else{
    // The listening gate must prevent this path, even under a
    // concurrent connection attempt during initial construction.
    *lock(&diagnostics)=Some("read event before ingress publication".into());
    return ActorDecision::Stop;
   };
   let (result,should_notify)={
    let mut guard=lock(&ingress);
    let result=guard.on_event(event);
    let should_notify=guard.needs_retry()||guard.next_timeout_delay().is_some();
    (result,should_notify)
   };
   if let Err(error)=result{
    *lock(&diagnostics)=Some(format!("{error:?}"));
   }
   if should_notify{
    retry.notify();
   }
   ActorDecision::Continue
  }).map_err(|error|io::Error::other(format!("cannot spawn inbound Actor: {error:?}")))?;
  struct ReaderGuard<'a>(&'a ActorRef<ReadEvent>,bool);
  impl Drop for ReaderGuard<'_>{
   fn drop(&mut self){if !self.1{self.0.close();}}
  }
  let mut reader_guard=ReaderGuard(&reader,false);
  // Two-phase startup: an external peer cannot be accepted until the
  // route, RetryDriver and backpressure policy have been published.
  let reactor=TcpReadReactor::bind_credit_controlled_paused_with_peer_limit(
   bind_addr,reader.clone(),limits.max_connections,limits.max_connections_per_ip,
   limits.max_read_chunk,limits.reactor_commands
  )?;
  let inbound=match target{
   Target::Mailbox(target)=>WireIngress::new(
    reactor.handle(),target,limits.max_connections,limits.max_pending_frames
   ),
   Target::Routed(target)=>WireIngress::new_routed(
    reactor.handle(),target,limits.max_connections,limits.max_pending_frames
   ),
   Target::RoutedInbox(inbox)=>WireIngress::new_routed_inbox(
    reactor.handle(),inbox,limits.max_connections,limits.max_pending_frames
   ),
   Target::Versioned(actor,registry)=>WireIngress::new_versioned(
    reactor.handle(),actor,registry,limits.max_connections,limits.max_pending_frames
   ),
   Target::VersionedRouted(actor,registry,responses)=>
    WireIngress::new_versioned_routed_with_responses(
     reactor.handle(),actor,registry,responses,
     limits.max_connections,limits.max_pending_frames
    ),
  }.and_then(|ingress|ingress.with_memory_limits(
   limits.max_pending_bytes_per_connection,limits.max_pending_bytes_total
  )).and_then(|ingress|ingress.with_incomplete_limit(
   limits.max_incomplete_bytes_total
  )).and_then(|ingress|ingress.with_partial_timeout(
   limits.partial_frame_timeout
  )).and_then(|ingress|ingress.with_handshake_timeout(
   limits.first_frame_timeout
  )).map_err(|error|io::Error::other(format!("cannot create Wire ingress: {error:?}")))?;
  let ingress=Arc::new(Mutex::new(inbound));
  let retry=WireRetryDriver::start(
   Arc::clone(&ingress),limits.retry_interval
  ).map_err(|error|io::Error::new(io::ErrorKind::InvalidInput,error))?;
  *lock(&published)=Some(Route{ingress:Arc::clone(&ingress),notify:retry.handle()});
  if let Some(inbox)=host_inbox.as_ref(){inbox.bind_retry(retry.handle());}
  let start=reactor.handle().start_accepting_confirmed()
   .map_err(|error|io::Error::other(format!("cannot queue listener activation: {error:?}")))?;
  start.wait(Duration::from_secs(2))?;
  reader_guard.1=true;
  drop(reader_guard);
  Ok(Self{reader,reactor,retry,ingress,last_ingress_error,host_inbox})
 }
 pub fn local_addr(&self)->SocketAddr{self.reactor.local_addr()}
 pub fn read_handle(&self)->ReadHandle{self.reactor.handle()}
 pub fn retry_stats(&self)->RetryStats{self.retry.stats()}
 pub fn last_error(&self)->Option<String>{
  lock(&self.last_ingress_error).clone()
   .or_else(||self.retry.last_error())
 }
 pub fn connections(&self)->usize{lock(&self.ingress).connections()}
 pub fn ingress_stats(&self)->crate::wire_ingress::IngressStats{
  lock(&self.ingress).stats()
 }
 /// No blocking cancellation from an Actor handler; invoke on a Host
 /// control thread. Callback/Actor state is owned outside this service.
 pub fn shutdown(&mut self){
  // Stop Actor admission, join the socket thread, then stop the retry
  // thread. Only then clear all owned frame buffers, leaving no handler
  // or kernel event able to publish another inbound session.
  if let Some(inbox)=self.host_inbox.as_ref(){inbox.close();}
  self.reader.close();
  self.reactor.shutdown();
  self.retry.shutdown();
  lock(&self.ingress).clear_after_shutdown();
 }
}
impl Drop for ActorWireServer{
 fn drop(&mut self){self.shutdown();}
}
#[cfg(test)]
mod tests{
 use super::*;
 use std::collections::BTreeMap;
 use std::io::Write;
 use std::net::TcpStream;
 use std::sync::mpsc;
 use cel_runtime::ActorDecision;
 use cel_schema::Value;
 use crate::wire_frames;
 #[test]
 fn public_bind_is_rejected_without_explicit_insecure_remote_opt_in(){
  let runtime=Runtime::new(1,8).unwrap();
  let actor=runtime.spawn(4,|_wire:WireEnvelope,_|ActorDecision::Continue).unwrap();
  let result=ActorWireServer::bind_mailbox(
   &runtime,"0.0.0.0:0",actor,InboundLimits::default()
  );
  assert!(matches!(result,Err(ref e) if e.kind()==io::ErrorKind::PermissionDenied));
 }
 #[test]
 fn saturated_downstream_mailbox_recovers_without_reordering_wire_messages(){
  use std::sync::atomic::{AtomicBool,Ordering};
  let runtime=Runtime::new(3,8).unwrap();
  let blocked=Arc::new(AtomicBool::new(true));
  let allow=Arc::clone(&blocked);
  let (tx,rx)=mpsc::sync_channel(8);
  let target=runtime.spawn(1,move|message:WireEnvelope,_|{
   if message.request_id==1{
    while allow.load(Ordering::Acquire){
     std::thread::sleep(Duration::from_millis(1));
    }
   }
   tx.send(message.request_id).unwrap();
   ActorDecision::Continue
  }).unwrap();
  let mut server=ActorWireServer::bind_mailbox(
   &runtime,"127.0.0.1:0",target,
   InboundLimits{
    max_read_chunk:4096,max_pending_frames:8,
    retry_interval:Duration::from_millis(5),
    ..InboundLimits::default()
   }
  ).unwrap();
  let mut client=TcpStream::connect(server.local_addr()).unwrap();
  let mut packet=Vec::new();
  for id in 1..=3u128{
   let wire=WireEnvelope{
    actor_type_id:91,schema_version:1,handler_id:10,request_id:id,
    arguments:Value::Record(BTreeMap::from([(1,Value::U64(id as u64))])),
   };
   packet.extend_from_slice(&wire_frames::encode(&wire).unwrap());
  }
  client.write_all(&packet).unwrap();
  std::thread::sleep(Duration::from_millis(30));
  blocked.store(false,Ordering::Release);
  for id in 1..=3u128{
   assert_eq!(rx.recv_timeout(Duration::from_secs(3)).unwrap(),id);
  }
  assert!(rx.recv_timeout(Duration::from_millis(30)).is_err());
  server.shutdown();
 }
 #[test]
 fn shutdown_clears_ingress_sessions_and_memory_counters(){
  let runtime=Runtime::new(2,8).unwrap();
  let target=runtime.spawn(8,|_wire:WireEnvelope,_|ActorDecision::Continue).unwrap();
  let mut server=ActorWireServer::bind_mailbox(
   &runtime,"127.0.0.1:0",target,InboundLimits::default()
  ).unwrap();
  let peer=TcpStream::connect(server.local_addr()).unwrap();
  // A remote TCP accept may still be enqueued when shutdown begins.
  server.shutdown();
  assert_eq!(server.ingress_stats().connections,0);
  assert_eq!(server.ingress_stats().pending_decoded_bytes,0);
  assert_eq!(server.ingress_stats().incomplete_frame_bytes,0);
  assert_eq!(server.ingress_stats().pending_closes,0);
  drop(peer);
 }
 #[test]
 fn cloned_reply_capability_cannot_admit_two_responses(){
  use crate::wire_replies::ReplyStatus;
  use crate::wire_routed::ReplyError;
  use std::io::Read as _;
  let runtime=Runtime::new(3,8).unwrap();
  let (tx,rx)=mpsc::sync_channel(2);
  let target=runtime.spawn(8,move|request:RoutedWire,_|{
   let copy=request.reply_port.clone();
   let accepted=request.reply(ReplyStatus::Ok,Value::U64(101));
   let duplicate=copy.send(ReplyStatus::Ok,Value::U64(102));
   tx.send((accepted.is_ok(),matches!(duplicate,Err(ReplyError::AlreadySent))))
    .unwrap();
   ActorDecision::Continue
  }).unwrap();
  let mut server=ActorWireServer::bind_routed(
   &runtime,"127.0.0.1:0",target,InboundLimits::default()
  ).unwrap();
  let mut client=TcpStream::connect(server.local_addr()).unwrap();
  client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
  let request=WireEnvelope{
   actor_type_id:42,schema_version:1,handler_id:5,request_id:17,
   arguments:Value::Record(BTreeMap::new())
  };
  client.write_all(&wire_frames::encode(&request).unwrap()).unwrap();
  assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(),(true,true));
  let mut prefix=[0;4];client.read_exact(&mut prefix).unwrap();
  let size=u32::from_le_bytes(prefix) as usize;
  let mut frame=vec![0u8;size];client.read_exact(&mut frame).unwrap();
  assert_eq!(crate::wire_replies::decode(&frame).unwrap().body,Value::U64(101));
  server.shutdown();
 }
 #[test]
 fn same_connection_returns_request_correlated_canonical_reply(){
  use std::io::Read as _;
  use crate::wire_replies::{ReplyDecoder,ReplyStatus};
  let runtime=Runtime::new(3,8).unwrap();
  let routed=runtime.spawn(16,move|request:RoutedWire,_|{
   request.reply(ReplyStatus::Ok,Value::U64(12345)).unwrap();
   ActorDecision::Continue
  }).unwrap();
  let mut server=ActorWireServer::bind_routed(
   &runtime,"127.0.0.1:0",routed,InboundLimits::default()
  ).unwrap();
  let mut socket=TcpStream::connect(server.local_addr()).unwrap();
  socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
  let message=WireEnvelope{
   actor_type_id:18,schema_version:2,handler_id:7,request_id:98765,
   arguments:Value::Record(BTreeMap::from([(1,Value::U64(1))]))
  };
  socket.write_all(&wire_frames::encode(&message).unwrap()).unwrap();
  let mut prefix=[0u8;4];
  socket.read_exact(&mut prefix).unwrap();
  let length=u32::from_le_bytes(prefix) as usize;
  assert!(length>0&&length<=cel_wire::MAX_FRAME);
  let mut payload=vec![0u8;length];
  socket.read_exact(&mut payload).unwrap();
  let mut decoder=ReplyDecoder::new();
  let mut packet=prefix.to_vec();
  packet.extend_from_slice(&payload);
  let result=decoder.feed(&packet).unwrap();
  assert_eq!(result.len(),1);
  let reply=&result[0];
  assert_eq!(reply.actor_type_id,18);
  assert_eq!(reply.schema_version,2);
  assert_eq!(reply.request_id,98765);
  assert_eq!(reply.status,ReplyStatus::Ok);
  assert_eq!(reply.body,Value::U64(12345));
  server.shutdown();
 }
 #[test]
 fn fire_and_forget_routed_requests_cannot_create_responses(){
  use crate::wire_routed::ReplyError;
  use crate::wire_replies::ReplyStatus;
  let runtime=Runtime::new(3,8).unwrap();
  let (tx,rx)=mpsc::sync_channel(2);
  let routed=runtime.spawn(8,move|request:RoutedWire,_|{
   let denied=request.reply(ReplyStatus::Ok,Value::U64(1));
   tx.send(matches!(denied,Err(ReplyError::Uncorrelated))).unwrap();
   ActorDecision::Continue
  }).unwrap();
  let mut server=ActorWireServer::bind_routed(
   &runtime,"127.0.0.1:0",routed,InboundLimits::default()
  ).unwrap();
  let mut socket=TcpStream::connect(server.local_addr()).unwrap();
  let message=WireEnvelope{
   actor_type_id:18,schema_version:1,handler_id:7,request_id:0,
   arguments:Value::Record(BTreeMap::new())
  };
  socket.write_all(&wire_frames::encode(&message).unwrap()).unwrap();
  assert!(rx.recv_timeout(Duration::from_secs(2)).unwrap());
  server.shutdown();
 }
 #[test]
 fn live_v1_to_v2_upgrade_keeps_old_client_rpc_on_same_socket(){
  use cel_app::{self,GuestProgram,GuestError};
  use cel_code_lifetime::CodeImage;
  use cel_schema::{Field,Kind,Schema};
  use crate::wire_client::{WireClient,ClientLimits};
  use crate::wire_response::WireResponseRegistry;
  fn program(version:u32)->Arc<GuestProgram>{
   let mut fields=vec![Field{
    id:1,name:"counter".into(),kind:Kind::I64,default:None
   }];
   if version>=2{
    fields.push(Field{
     id:2,name:"active".into(),kind:Kind::Bool,
     default:Some(Value::Bool(true))
    });
   }
   let state_schema=Schema{type_id:100,version,fields};
   Arc::new(GuestProgram::new(
    Arc::new(CodeImage::new(
     version as u64,[version as u8;32],version,()
    )),state_schema,
    |_actor,state,message|{
     let Value::Record(args)=message else{return Err(GuestError::Rejected)};
     if args.get(&0)!=Some(&Value::U64(7)){
      return Err(GuestError::Rejected);
     }
     let Some(Value::I64(delta))=args.get(&1) else{
      return Err(GuestError::Rejected);
     };
     let Value::Record(state)=state else{return Err(GuestError::Rejected)};
     let Some(Value::I64(counter))=state.get_mut(&1) else{
      return Err(GuestError::Rejected);
     };
     *counter=counter.checked_add(*delta).ok_or(GuestError::Rejected)?;
     Ok(Value::I64(*counter))
    }
   ).unwrap())
  }
  let runtime=Runtime::new(3,8).unwrap();
  let actor=cel_app::spawn(
   &runtime,16,program(1),
   Value::Record(BTreeMap::from([(1,Value::I64(0))]))
  ).unwrap();
  let registry=Arc::new(WireRegistry::new());
  registry.register(100,7,Schema{
   type_id:100,version:1,
   fields:vec![Field{
    id:1,name:"delta".into(),kind:Kind::I64,default:None
   }]
  }).unwrap();
  registry.register(100,7,Schema{
   type_id:100,version:2,
   fields:vec![
    Field{id:1,name:"delta".into(),kind:Kind::I64,default:None},
    Field{id:2,name:"flag".into(),kind:Kind::Bool,
     default:Some(Value::Bool(false))}
   ]
  }).unwrap();
  let responses=Arc::new(WireResponseRegistry::new());
  // Explicitly permit stable V2 i64 results on the old V1 contract.
  responses.register(100,2,1,Ok).unwrap();
  let mut server=ActorWireServer::bind_versioned_routed_with_responses(
   &runtime,"127.0.0.1:0",actor.clone(),registry,responses,
   InboundLimits::default()
  ).unwrap();
  let mut client=WireClient::connect(server.local_addr(),ClientLimits::default())
   .unwrap();
  let request=WireEnvelope{
   actor_type_id:100,schema_version:1,handler_id:7,request_id:0,
   arguments:Value::Record(BTreeMap::from([(1,Value::I64(7))]))
  };
  let first=client.handle().call(request.clone(),Duration::from_secs(3))
   .unwrap().wait(Duration::from_secs(3)).unwrap();
  assert_eq!(first.body,Value::I64(7));
  actor.migrate_additive(program(2)).unwrap();
  let second_receipt=client.handle().call(request.clone(),Duration::from_secs(3))
   .unwrap();
  let second_id=second_receipt.request_id;
  let second=second_receipt.wait(Duration::from_secs(3)).unwrap();
  assert_eq!(second.body,Value::I64(14));
  assert_eq!(second.schema_version,1);
  // Two distinct client sessions SHOULD NOT both start with ID=1.
  // Otherwise ProgramCell's Actor-scoped replay table would reject
  // the next perfectly legitimate client as ReplayConflict.
  let mut other=WireClient::connect(server.local_addr(),ClientLimits::default())
   .unwrap();
  let third_receipt=other.handle().call(request,Duration::from_secs(3))
   .unwrap();
  assert_ne!(second_id>>64,third_receipt.request_id>>64);
  let third=third_receipt.wait(Duration::from_secs(3)).unwrap();
  assert_eq!(third.body,Value::I64(21));
  assert_eq!(third.schema_version,1);
  let Value::Record(state)=cel_schema::decode(&actor.snapshot().unwrap())
   .unwrap() else{panic!("state must remain a record")};
  assert_eq!(state.get(&1),Some(&Value::I64(21)));
  assert_eq!(state.get(&2),Some(&Value::Bool(true)));
  other.shutdown();
  client.shutdown();
  server.shutdown();
 }
 #[test]
 fn fully_wired_server_handles_fragmented_frames_without_external_retry_setup(){
  let runtime=Runtime::new(3,8).unwrap();
  let (tx,rx)=mpsc::sync_channel(4);
  let actor=runtime.spawn(16,move|wire:WireEnvelope,_|{
   tx.send(wire).unwrap();
   ActorDecision::Continue
  }).unwrap();
  let mut server=ActorWireServer::bind_mailbox(
   &runtime,"127.0.0.1:0",actor,
   InboundLimits{max_read_chunk:7,..InboundLimits::default()}
  ).unwrap();
  let mut client=TcpStream::connect(server.local_addr()).unwrap();
  let original=WireEnvelope{
   actor_type_id:91,schema_version:1,handler_id:10,request_id:1001,
   arguments:Value::Record(BTreeMap::from([(1,Value::U64(37))])),
  };
  let bytes=wire_frames::encode(&original).unwrap();
  for chunk in bytes.chunks(5){client.write_all(chunk).unwrap();}
  assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(),original);
  assert_eq!(server.last_error(),None);
  let report=server.ingress_stats();
  assert_eq!(report.pending_decoded_bytes,0);
  assert_eq!(report.incomplete_frame_bytes,0);
  assert!(report.connections<=1);
  server.shutdown();
 }
 #[test]
 fn host_routed_inbox_preserves_request_fifo_across_full_queue(){
  use std::time::Instant;
  use crate::routed_inbox::RoutedWireInbox;
  let runtime=Runtime::new(2,8).unwrap();
  let inbox=Arc::new(RoutedWireInbox::new(1,cel_wire::MAX_FRAME).unwrap());
  let mut server=ActorWireServer::bind_routed_inbox(
   &runtime,"127.0.0.1:0",Arc::clone(&inbox),
   InboundLimits{
    max_read_chunk:4096,retry_interval:Duration::from_millis(5),
    ..InboundLimits::default()
   }
  ).unwrap();
  let mut client=TcpStream::connect(server.local_addr()).unwrap();
  let mut packet=Vec::new();
  for id in [3001u128,3002]{
   let wire=WireEnvelope{
    actor_type_id:91,schema_version:1,handler_id:10,request_id:id,
    arguments:Value::Record(BTreeMap::from([(1,Value::U64(id as u64))])),
   };
   packet.extend_from_slice(&wire_frames::encode(&wire).unwrap());
  }
  client.write_all(&packet).unwrap();
  let deadline=Instant::now()+Duration::from_secs(3);
  while inbox.active()!=1{
   assert!(Instant::now()<deadline,"first message did not reach inbox");
   std::thread::yield_now();
  }
  assert!(inbox.queued_bytes()>0);
  let first=inbox.pop().expect("first request");
  assert_eq!(first.envelope.request_id,3001);
  assert_eq!(first.reply_port.request_id(),3001);
  // Popping the first request wakes the shared ingress retry worker.
  // It MUST preserve the second request; no handler/drop-on-full.
  while inbox.active()!=1{
   assert!(Instant::now()<deadline,"pending read never resumed");
   std::thread::yield_now();
  }
  let second=inbox.pop().expect("second request");
  assert_eq!(second.envelope.request_id,3002);
  assert_eq!(second.reply_port.request_id(),3002);
  assert_eq!(inbox.queued_bytes(),0);
  server.shutdown();
  assert!(inbox.is_closed());
  assert!(inbox.pop().is_none());
 }

}
