//! A link also reserves a target-side exit slot; neither side guesses death
//! from an unkeyed address or uses the diagnostic journal as delivery.
use super::*;
type ExitCandidate=((NodeName,u64,Reference),Arc<Slot>,MonitorEvent);
pub(super) fn publish(remote:&mut Remote,reason:MonitorReason,wakes:&mut Vec<CompletionWaker>){
 if remote.ended||remote.down.is_some(){return;}
 let(Some(observer),Some(slot))=(remote.observer,remote.slot.as_ref())else{return};
 remote.ended=true;remote.ack_pending=false;
 lock(&slot.latch).event=Some(MonitorEvent{peer:remote.identity.clone(),connection_id:remote.session,target:Some(observer),address_kind:"actor",reason,arrived:Instant::now()});
 if let Some(wake)=&remote.wake{wakes.push(Arc::clone(wake));}
}
impl Handle{
 pub fn unpublish_address(&self,address:RemoteActor,reason:RemoteExit){
  let name=read_lock(&self.shared.exports).name_by_addr(&address).cloned();
  if let Some(name)=name{self.remove_export(&name,Some(address),reason);}
 }
 /// The embedding supplies its real observer Actor slot, never caller text.
 pub fn link_remote(&self,binding:&Binding,observer_slot:u64,timeout:Duration)->Result<Monitor,Error>{
  milliseconds(timeout)?;if observer_slot==0{return Err(Error::Protocol);}
  let observer=RemoteActor{slot:observer_slot,generation:1,owner:self.shared.local.id,owner_epoch:self.shared.local.incarnation};
  self.make_monitor(&binding.peer,Some(binding),timeout,Some(observer))
 }
 pub fn exported_bindings(&self)->Vec<Binding>{read_lock(&self.shared.exports).values().map(|export|export.binding.clone()).collect()}
 /// Poll only exports owned by this embedding; claim custody survives
 /// delivery pressure and can be restored by dropping the claim.
 pub fn try_claim_link_exit(&self,recipient:RemoteActor)->Result<Option<MonitorClaim>,Error>{
  let book=lock(&self.shared.monitors);let mut selected:Option<ExitCandidate>=None;
  for(key,remote) in &book.remote{
   if remote.packet.route!=recipient||remote.observer.is_none(){continue;}
   let slot=remote.slot.as_ref().unwrap();let latch=lock(&slot.latch);
   if latch.claimed||latch.consumed{continue;}let Some(event)=latch.event.clone()else{continue};
   if selected.as_ref().is_none_or(|(_,_,old)|event.arrived<old.arrived){selected=Some((key.clone(),Arc::clone(slot),event));}
  }
  let Some((key,slot,event))=selected else{return Ok(None)};
  lock(&slot.latch).claimed=true;
  Ok(Some(MonitorClaim{shared:Arc::downgrade(&self.shared),reference:key.2,slot,event,committed:false,remote:Some(key),recipient:Some(recipient)}))
 }
}
impl Monitor{
 /// Send this link owner's terminal reason. Ordinary Drop/Unlink never
 /// sends an exit. The bounded tombstone lasts until write or session loss.
 pub fn owner_exited(&self,reason:RemoteExit)->Result<(),Error>{
  if !matches!(reason,RemoteExit::Normal|RemoteExit::Stopped|RemoteExit::Failed|RemoteExit::Shutdown){return Err(Error::Protocol);}
  let Some(shared)=self.shared.upgrade()else{return Err(Error::Closed)};
  let name={
   let mut book=lock(&shared.monitors);let Some(local)=book.local.get_mut(&self.reference)else{return Ok(())};
   if !Arc::ptr_eq(&local.slot,&self.slot)||local.packet.as_ref().is_none_or(|packet|packet.kind!=Kind::Link){return Err(Error::Protocol);}
   if local.remote_done||local.cleanup_done{return Ok(());}
   local.exit=Some(reason);local.cancelled=true;local.peer.name.clone()
  };
  if let Some(peer)=shared.peers.get(&name){let _guard=lock(&peer.state);peer.changed.notify_all();}Ok(())
 }
}
