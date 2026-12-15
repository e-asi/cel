use super::*;
use crate::release::{Command,Reply};
impl Handle{
 /// Local administrator ACL, independent of Cookie node admission.
 pub fn allow_release_coordinator(&self,peer:NodeName,allow:bool)->Result<(),Error>{
  let mut allowed=lock(&self.shared.release_peers);
  if allow{if !self.shared.peers.contains_key(&peer){return Err(Error::Limit);}allowed.insert(peer);}else{allowed.remove(&peer);}Ok(())
 }
 pub fn release_command(&self,peer:&NodeName,scope:&str,command:Command,timeout:Duration)->Result<Pending,Error>{
  if !valid_name(scope){return Err(Error::Protocol);}let target=self.shared.peers.get(peer).ok_or(Error::PeerMissing)?;let lease=Arc::clone(&lock(&target.state).lease);
  self.submit(peer,lease.connection_id(),Packet{kind:Kind::Release,reference:Reference::fresh().map_err(|_|Error::Limit)?,actor:wire::CONTROL_TYPE,version:1,directory:[0;32],handler:0,ttl:milliseconds(timeout)?,route:control(&lease.info().peer),name:scope.into(),body:command.encode()?,trace:None},timeout)
 }
 /// Trusted causal admission for work descended from an accepted Actor call.
 pub fn request_continuation(&self,binding:&Binding,reference:Reference,handler:u32,payload:Vec<u8>,timeout:Duration)->Result<Pending,Error>{
  self.request_continuation_with_reply_limit(binding,reference,handler,payload,timeout,MAX_BODY)
 }
 pub fn request_continuation_with_reply_limit(&self,binding:&Binding,reference:Reference,handler:u32,payload:Vec<u8>,timeout:Duration,reply_limit:usize)->Result<Pending,Error>{
  self.submit_with_reply_limit(&binding.peer,binding.connection_id,Packet{kind:Kind::CallContinuation,reference,actor:binding.actor_type,version:binding.version,directory:binding.directory,handler,ttl:milliseconds(timeout)?,route:binding.address,name:String::new(),body:payload,trace:None},timeout,reply_limit)
 }
}
impl Incoming{
 pub fn release_authorized(&self)->bool{matches!(self.operation,IncomingKind::Release{..})&&lock(&self.shared.release_peers).contains(&self.peer)}
 pub fn is_continuation(&self)->bool{self.packet.kind==Kind::CallContinuation}
 pub fn origin_identity(&self)->Option<NodeIdentity>{let peer=self.shared.peers.get(&self.peer)?;let state=lock(&peer.state);(state.lease.connection_id()==self.connection_id&&state.health.down.is_none()).then(||state.lease.info().peer.clone())}
 #[expect(clippy::result_large_err)] // Preserve incoming custody for retry without another allocation.
 pub fn release_reply(self,reply:Reply)->Result<WriteReceipt,(Error,Self)>{
  let IncomingKind::Release{command,..}=&self.operation else{return Err((Error::Protocol,self))};
  if command.transaction!=reply.transaction||command.release!=reply.release{return Err((Error::Protocol,self));}
  let bytes=match reply.encode(){Ok(bytes)=>bytes,Err(error)=>return Err((error,self))};let route=self.packet.route;self.control_reply(Kind::Released,route,bytes)
 }
}
