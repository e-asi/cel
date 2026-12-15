//! Session liveness and once-only, generation-fenced transition publishing.
use super::*;
#[derive(Clone,Debug)]
pub struct LivenessConfig{pub interval:Duration,pub timeout:Duration}
impl Default for LivenessConfig{fn default()->Self{Self{interval:Duration::from_secs(5),timeout:Duration::from_secs(20)}}}
impl LivenessConfig{
 pub fn validate(&self)->Result<(),String>{
  if self.interval<Duration::from_millis(250)||self.interval>Duration::from_secs(10){return Err("node heartbeat interval must be 250..=10000 ms".into());}
  if self.timeout>Duration::from_secs(60)||self.timeout<self.interval*3||self.timeout+self.interval>Duration::from_secs(60){return Err("node dead timeout must be at least three heartbeat intervals; timeout + interval must be <=60000 ms".into());}Ok(())
 }
}
pub(super) enum Control{Pong{session:u64,reference:Reference}}
pub(super) struct Health{pub last_rx:Instant,pub next_ping:Instant,pub pending:Option<(Reference,Instant)>,pub down:Option<DownReason>,pub pings:u64,pub pongs:u64}
impl Health{pub fn new(interval:Duration)->Self{let now=Instant::now();Self{last_rx:now,next_ping:now+interval,pending:None,down:None,pings:0,pongs:0}}}
#[derive(Clone,Debug)]
pub struct PeerInfo{
 pub peer:NodeIdentity,pub connection_id:u64,pub connected:bool,pub reason:Option<DownReason>,
 pub received_ago_ms:u64,pub sent_heartbeats:u64,pub received_heartbeats:u64,
 pub reconnect_attempts:u64,pub reconnects:u64,pub retry_in_ms:u64,pub retry_error:Option<&'static str>,
 pub send_credit_frames:u64,pub send_credit_bytes:u64,pub receive_inflight_frames:u64,pub receive_inflight_bytes:u64,
 pub reply_credit_frames:u64,pub reply_credit_bytes:u64,pub reply_inflight_frames:u64,pub reply_inflight_bytes:u64,
 pub replace_ready:bool,
}
pub fn reason_name(reason:DownReason)->&'static str{match reason{
 DownReason::ExplicitDisconnect=>"disconnect",DownReason::TransportLost=>"transport_lost",DownReason::HeartbeatTimeout=>"heartbeat_timeout",
 DownReason::ProtocolError=>"protocol_error",DownReason::AuthenticationFailed=>"authentication_failed",DownReason::IdentityMismatch=>"identity_mismatch",DownReason::Shutdown=>"shutdown",
}}
pub(super) fn transport_reason(error:&crate::transport::TransportError)->DownReason{
 use crate::transport::{TransportError,RejectReason};
 match error{TransportError::Rejected(RejectReason::Unauthorized|RejectReason::MissingCookie)=>DownReason::AuthenticationFailed,
  TransportError::Rejected(RejectReason::ExpectedIdentityMismatch|RejectReason::IdentityChanged|RejectReason::IncomingRoute)=>DownReason::IdentityMismatch,
  TransportError::Rejected(_)=>DownReason::ProtocolError,_=>DownReason::TransportLost}
}
pub(super) fn snapshot(peer:&Peer)->PeerInfo{
 let state=lock(&peer.state);let health=&state.health;let available=state.credit.available();let used=state.credit.in_flight();let reply=state.responses.available();let held=state.responses.in_flight();
 PeerInfo{peer:state.lease.info().peer.clone(),connection_id:state.lease.connection_id(),connected:health.down.is_none()&&state.lease.is_open(),reason:health.down,
  received_ago_ms:health.last_rx.elapsed().as_millis().min(u64::MAX as u128) as u64,sent_heartbeats:health.pings,received_heartbeats:health.pongs,
  reconnect_attempts:state.attempts,reconnects:state.reconnects,retry_in_ms:state.retry_at.map_or(0,|at|at.saturating_duration_since(Instant::now()).as_millis().min(u64::MAX as u128) as u64),retry_error:state.retry_error,
  send_credit_frames:available.frames,send_credit_bytes:available.bytes,receive_inflight_frames:used.frames,receive_inflight_bytes:used.bytes,
  reply_credit_frames:reply.frames,reply_credit_bytes:reply.bytes,reply_inflight_frames:held.frames,reply_inflight_bytes:held.bytes,replace_ready:state.down_published}
}
pub(super) fn close_peer(shared:&Shared,name:&NodeName,session:u64,reason:DownReason){
 let peer=&shared.peers[name];
 {
  let mut state=lock(&peer.state);if state.lease.connection_id()!=session||state.health.down.is_some(){return;}
  // Queued requests observe the old lease's atomic close without this lock.
  let _=state.lease.close();state.health.down=Some(reason);
 }
 fail_peer(shared,name,session,Error::DeliveryUnknown);
 monitor::peer_closed(shared,name,session,reason);
 let mut state=lock(&peer.state);
 if state.lease.connection_id()==session&&!state.down_published{
  lock(&shared.events).push(NodeEvent::NodeDown{peer:state.lease.info().peer.clone(),visibility:state.lease.info().visibility,connection_id:session,reason});
  state.down_published=true;
 }
 peer.changed.notify_all();
}
pub(super) fn control_message(shared:&Shared,lease:&PeerLease,kind:Kind,reference:Reference,body:Vec<u8>)->Result<Message,Error>{
 let packet=Packet{kind,reference,actor:wire::CONTROL_TYPE,version:1,directory:[0;32],handler:0,ttl:0,route:control(&lease.info().peer),name:String::new(),body,trace:None};
 let payload=wire::encode(&packet)?;
 Ok(Message{origin:shared.local.id,destination:packet.route,type_id:packet.actor,wire_version:1,request_id:u128::from(reference.parts()[2]),flags:0,payload})
}
pub(super) fn send_control(shared:&Shared,name:&NodeName,lease:&PeerLease,kind:Kind,reference:Reference,body:Vec<u8>)->bool{
 let message=match control_message(shared,lease,kind,reference,body){Ok(message)=>message,Err(_)=>{close_peer(shared,name,lease.connection_id(),DownReason::ProtocolError);return false;}};
 match lease.send(&message){Ok(_)=>true,Err(error)=>{close_peer(shared,name,lease.connection_id(),transport_reason(&error));false}}
}
pub(super) fn tick(shared:&Shared,name:&NodeName,lease:&PeerLease)->bool{
 let peer=&shared.peers[name];let now=Instant::now();
 let next={
  let mut state=lock(&peer.state);
  if state.lease.connection_id()!=lease.connection_id()||state.health.down.is_some(){return false;}
  let health=&mut state.health;
  if now.saturating_duration_since(health.last_rx)>=shared.liveness.timeout||health.pending.is_some_and(|(_,sent)|now.saturating_duration_since(sent)>=shared.liveness.timeout){
   drop(state);close_peer(shared,name,lease.connection_id(),DownReason::HeartbeatTimeout);return false;
  }
  if now<health.next_ping||health.pending.is_some(){None}else{
   let reference=match Reference::fresh(){Ok(reference)=>reference,Err(_)=>{drop(state);close_peer(shared,name,lease.connection_id(),DownReason::TransportLost);return false;}};
   health.pending=Some((reference,now));health.next_ping=now+shared.liveness.interval;Some(reference)
  }
 };
 if let Some(reference)=next{
  if !send_control(shared,name,lease,Kind::Ping,reference,vec![]){return false;}
  let mut state=lock(&peer.state);if state.lease.connection_id()==lease.connection_id(){state.health.pings=state.health.pings.saturating_add(1);}
 }true
}
pub(super) fn received(shared:&Shared,name:&NodeName,lease:&PeerLease,packet:&Packet,state:&mut PeerState)->Result<bool,Error>{
 let peer=&shared.peers[name];
 if state.lease.connection_id()!=lease.connection_id()||state.health.down.is_some(){return Err(Error::StaleBinding);}
 state.health.last_rx=Instant::now();
 match packet.kind{
  Kind::Ping=>{
   if packet.route!=control(&shared.local){return Err(Error::Protocol);}
   peer.controls.try_send(Control::Pong{session:lease.connection_id(),reference:packet.reference}).map_err(|_|Error::Full)?;peer.changed.notify_all();Ok(true)
  },
  Kind::Pong=>{
   if packet.route!=control(&shared.local){return Err(Error::Protocol);}
   if state.health.pending.is_some_and(|(reference,_)|reference==packet.reference){state.health.pending=None;state.health.pongs=state.health.pongs.saturating_add(1);}Ok(true)
  },
  Kind::Credit=>{
   if packet.route!=control(&shared.local){return Err(Error::Protocol);}
   let grant=|offset|credit::Grant{frames:u64::from_le_bytes(packet.body[offset..offset+8].try_into().unwrap()),bytes:u64::from_le_bytes(packet.body[offset+8..offset+16].try_into().unwrap())};
   state.credit.accept_grant(grant(0))?;state.responses.accept_grant(grant(16))?;peer.changed.notify_all();Ok(true)
  },
  _=>Ok(false),
 }
}
