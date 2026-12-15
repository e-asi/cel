//! Owner-node process groups. Membership outlives peer sessions and is
//! removed only when its exact local export retires, never from a log event.
use super::*;
use std::collections::HashSet;

const MAX_GROUP_MEMBERS:usize=128;

#[derive(Default)]
pub(super) struct Book{members:BTreeMap<String,HashSet<RemoteActor>>}
pub(super) fn forget(shared:&Shared,address:RemoteActor){let mut book=lock(&shared.groups);book.members.retain(|_,members|{members.remove(&address);!members.is_empty()});}
fn mutate(shared:&Shared,name:&str,binding:&Binding,join:bool)->Result<bool,Error>{
 if !valid_name(name){return Err(Error::Protocol);}let exports=read_lock(&shared.exports);
 let export=exports.get_by_addr(&binding.address).ok_or(Error::UnknownExport)?;
 if export.binding.actor_type!=binding.actor_type||export.binding.version!=binding.version||export.binding.directory!=binding.directory{return Err(Error::Schema);}
 let mut book=lock(&shared.groups);
 if !join{
  let changed=book.members.get_mut(name).is_some_and(|members|members.remove(&binding.address));
  if book.members.get(name).is_some_and(HashSet::is_empty){book.members.remove(name);}return Ok(changed);
 }
 if let Some(members)=book.members.get(name){
  if members.contains(&binding.address){return Ok(false);}
  if members.len()>=MAX_GROUP_MEMBERS{return Err(Error::Full);}
 }
 book.members.entry(name.into()).or_default().insert(binding.address);Ok(true)
}
fn snapshot(shared:&Shared,name:&str,actor:u128,version:u32,directory:[u8;32])->Vec<Binding>{
 let exports=read_lock(&shared.exports);let book=lock(&shared.groups);let Some(members)=book.members.get(name)else{return vec![]};
 let mut found=members.iter().filter_map(|addr|exports.get_by_addr(addr))
  .filter(|export|export.binding.actor_type==actor&&export.binding.version==version&&export.binding.directory==directory)
  .map(|export|export.binding.clone()).collect::<Vec<_>>();found.sort_by_key(|binding|(binding.address.slot,binding.address.generation));found
}
impl Handle{
 pub fn group_join_local(&self,name:&str,binding:&Binding)->Result<bool,Error>{mutate(&self.shared,name,binding,true)}
 pub fn group_leave_local(&self,name:&str,binding:&Binding)->Result<bool,Error>{mutate(&self.shared,name,binding,false)}
 pub fn remote_group_change(&self,binding:&Binding,name:&str,join:bool,timeout:Duration)->Result<Pending,Error>{
  if !self.binding_live(binding){return Err(Error::StaleBinding);}
  self.submit(&binding.peer,binding.connection_id,Packet{kind:if join{Kind::GroupJoin}else{Kind::GroupLeave},reference:Reference::fresh().map_err(|_|Error::Limit)?,
   actor:binding.actor_type,version:binding.version,directory:binding.directory,handler:0,ttl:milliseconds(timeout)?,route:binding.address,name:name.into(),body:vec![],trace:None},timeout)
 }
 pub fn remote_group_members(&self,peer:&NodeName,name:&str,actor:u128,version:u32,directory:[u8;32],timeout:Duration)->Result<Pending,Error>{
  let target=self.shared.peers.get(peer).ok_or(Error::PeerMissing)?;let lease=Arc::clone(&lock(&target.state).lease);
  self.submit(peer,lease.connection_id(),Packet{kind:Kind::GroupQuery,reference:Reference::fresh().map_err(|_|Error::Limit)?,actor,version,directory,handler:0,ttl:milliseconds(timeout)?,
   route:control(&lease.info().peer),name:name.into(),body:vec![],trace:None},timeout)
 }
}
pub(super) fn receive(shared:&Arc<Shared>,name:&NodeName,session:u64,packet:Packet,credit:ReceiveCredit)->Result<(),Error>{
 let state=lock(&shared.peers[name].state);if state.lease.connection_id()!=session||state.health.down.is_some(){return Err(Error::StaleBinding);}
 let mut response=packet.header();response.ttl=0;
 if packet.kind==Kind::GroupQuery{
  if packet.route!=control(&shared.local){return Err(Error::Protocol);}
  let members=snapshot(shared,&packet.name,packet.actor,packet.version,packet.directory);
  if members.len()>MAX_GROUP_MEMBERS||u16::try_from(members.len()).is_err(){
   response.kind=Kind::Error;response.body=b"group exceeds wire limit".to_vec();
  }else{
   response.kind=Kind::GroupMembers;
   response.body.extend_from_slice(&(members.len() as u16).to_le_bytes());
   for member in members{response.body.extend_from_slice(&member.address.slot.to_le_bytes());response.body.extend_from_slice(&member.address.generation.to_le_bytes());}
  }
 }else{
  let binding=Binding{peer:shared.local.name.clone(),connection_id:0,address:packet.route,actor_type:packet.actor,version:packet.version,directory:packet.directory};
  let changed=if packet.name.starts_with("$spawn:"){Err(Error::Protocol)}else{mutate(shared,&packet.name,&binding,packet.kind==Kind::GroupJoin)};
  match changed{
   Ok(changed)=>{response.kind=Kind::GroupChanged;response.body=vec![u8::from(changed)];},
   Err(_)=>{response.kind=Kind::Error;response.body=b"group change rejected".to_vec();},
  }
 }drop(state);enqueue_credited(shared,name,session,&response,None,None,Some(credit))
}
pub(super) fn decode_members(packet:&Packet,name:&NodeName,lease:&PeerLease)->Result<Vec<Binding>,Error>{
 if packet.body.len()<2{return Err(Error::Protocol);}let count=u16::from_le_bytes(packet.body[..2].try_into().unwrap()) as usize;
 if packet.body.len()!=2+count*16{return Err(Error::Protocol);}
 let mut seen=HashSet::new();let mut bindings=Vec::with_capacity(count);
 for item in packet.body[2..].as_chunks::<16>().0{
  let slot=u64::from_le_bytes(item[..8].try_into().unwrap());let generation=u64::from_le_bytes(item[8..].try_into().unwrap());
  if slot==0||generation==0||!seen.insert((slot,generation)){return Err(Error::Protocol);}
  bindings.push(Binding{peer:name.clone(),connection_id:lease.connection_id(),address:RemoteActor{slot,generation,owner:lease.info().peer.id,owner_epoch:lease.info().peer.incarnation},actor_type:packet.actor,version:packet.version,directory:packet.directory});
 }Ok(bindings)
}
