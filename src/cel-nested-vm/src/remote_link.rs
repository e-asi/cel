//! Bidirectional links retain real local Actor handles and route target-side
//! exits only to explicitly bound resident exports. No network thread runs VM.
use super::*;
use crate::scheduled_actor::{ScheduledActor,ExitReason};
struct Publication{effect:Option<Effect>,permit:Option<Permit>,receipt:Option<StartReceipt>}
impl Drop for Publication{fn drop(&mut self){if let Some(effect)=&self.effect{effect.cancel_wait();}}}
struct Link{caller:Arc<ScheduledActor>,binding:rpc::Binding,monitor:rpc::Monitor,start:Arc<AtomicU8>,publication:Option<Publication>}
fn remote_reason(reason:ExitReason)->rpc::RemoteExit{match reason{
 ExitReason::Normal=>rpc::RemoteExit::Normal,ExitReason::Stopped=>rpc::RemoteExit::Stopped,ExitReason::Failed(_)|ExitReason::NoProcess=>rpc::RemoteExit::Failed,ExitReason::Shutdown=>rpc::RemoteExit::Shutdown,
}}
impl Drop for Link{fn drop(&mut self){if let Some(reason)=self.caller.exit_reason(){let _=self.monitor.owner_exited(remote_reason(reason));}}}
struct Guard(Arc<AtomicBool>);
impl Drop for Guard{fn drop(&mut self){self.0.store(false,Ordering::Release);}}
struct Wait{caller:u64,at:Instant,effect:Effect,permit:Permit,_guard:Guard}
pub(crate) struct Receipt{claim:Option<cel_mailbox::ReceiveClaim<rpc::MonitorEvent,Reference>>,_guard:Guard}
impl Receipt{pub(crate) fn commit(mut self){drop(self.claim.take().unwrap().commit());}}
#[derive(Default)]
pub(super) struct State{
 links:Vec<Link>,exports:HashMap<cel_distributed::RemoteActor,Arc<ScheduledActor>>,
 signals:HashMap<u64,Arc<RefMailbox<rpc::MonitorEvent>>>,waiting_flags:HashMap<u64,Arc<AtomicBool>>,waiting:Vec<Wait>,
}
impl Drop for State{fn drop(&mut self){for wait in self.waiting.drain(..){wait.effect.cancel_wait();}}}
fn key()->Reference{Reference::from_parts([1,1,1]).unwrap()}
fn event_value(event:&rpc::MonitorEvent)->Value{
 let target=event.target.expect("linked Actor identity");
 Value::Record(vec![Value::Text(event.peer.name.to_string()),Value::U64(event.connection_id),Value::U64(event.peer.incarnation),
  Value::U64(target.slot),Value::U64(target.generation),Value::Text(event.address_kind.into()),Value::Text(event.reason.kind().into()),Value::Text(event.reason.name().into())])
}
impl State{
 pub(super) fn retire_exports(&mut self,node:&rpc::Handle){
  for(address,actor) in self.exports.drain(){
   node.unpublish_address(address,actor.exit_reason().map(remote_reason).unwrap_or(rpc::RemoteExit::Shutdown));
  }
 }
 pub(super) fn bind_root(&mut self,node:&rpc::Handle,root:Arc<ScheduledActor>)->Result<(),Fault>{
  if root.is_closed()||!self.exports.is_empty(){return Err(invalid("remote link root must be live and bound once"));}
  for binding in node.unbound_exports().into_iter().filter(|binding|binding.actor_type==root.actor_type){
   node.bind_export_context(binding.address,root.export_owner_id()).map_err(|e|invalid(e.to_string()))?;
   self.exports.insert(binding.address,Arc::clone(&root));
  }Ok(())
 }
 pub(super) fn bind_export(&mut self,node:&rpc::Handle,address:cel_distributed::RemoteActor,root:Arc<ScheduledActor>)->Result<(),Fault>{
  if root.is_closed(){return Err(Fault::Cancelled);}
  if self.exports.get(&address).is_some_and(|old|!Arc::ptr_eq(old,&root)){return Err(invalid("export belongs to another Actor"));}
  let binding=node.exported_bindings().into_iter().find(|binding|binding.address==address&&binding.actor_type==root.actor_type).ok_or_else(||invalid("export/root type mismatch"))?;
  node.bind_export_context(binding.address,root.export_owner_id()).map_err(|e|invalid(e.to_string()))?;self.exports.insert(address,root);Ok(())
 }
 fn signal(&mut self,owner:&Owner,caller:u64,event:rpc::MonitorEvent){
  if owner.remote_link_exit(caller,&event,false){
   let queue=self.signals.entry(caller).or_insert_with(||Arc::new(RefMailbox::new(usize::MAX)));
   if queue.try_send(key(),event.clone()).is_err(){owner.remote_link_exit(caller,&event,true);}
  }
 }
}
impl super::State{
 #[allow(clippy::result_large_err)]
 pub(super) fn link_route(&mut self,owner:&Owner,catalog:&Catalog,job:Job,operation:&Operation,ready:&mut VecDeque<Ready>)->Result<(),(Fault,Effect)>{
  let fail=|fault,job:Job|Err((fault,job.effect));
  let Some(remote)=self.remote.clone()else{return fail(invalid("remote node is disabled"),job)};
  let args=job.effect.request().arguments.as_slice();let actor_type=catalog.plans[&operation.actor].contract().actor_type_id;
  if operation.kind==Kind::ReceiveRemoteExit{
   if let Err(fault)=owner.validate_actor(job.caller,actor_type){return fail(fault,job);}
   let [Value::U64(timeout)]=args else{return fail(invalid("receive_remote_exit expects timeout milliseconds"),job)};
   let flag=self.links.waiting_flags.entry(job.caller).or_insert_with(||Arc::new(AtomicBool::new(false)));
   if flag.swap(true,Ordering::AcqRel){return fail(invalid("Actor already has a remote-exit waiter"),job);}
   let guard=Guard(Arc::clone(flag));let at=Instant::now()+Duration::from_millis(*timeout);
   self.links.waiting.push(Wait{caller:job.caller,at,effect:job.effect,permit:job.permit,_guard:guard});return Ok(());
  }
  let [Value::Record(parts)]=args else{return fail(invalid("link_remote requires RemoteRef"),job)};
  let [Value::U64(domain),Value::U64(id)]=parts.as_slice()else{return fail(invalid("invalid RemoteRef carrier"),job)};
  if *domain!=owner.domain(){return fail(invalid("RemoteRef belongs to another runtime"),job);}
  let Some(binding)=self.imports.get(id).cloned()else{
   if operation.kind==Kind::UnlinkRemote{result(job.effect,Some(Value::Bool(false)),job.permit,ready);return Ok(());}
   return fail(invalid("stale RemoteRef"),job);
  };
  let contract=catalog.plans[&operation.actor].contract();
  if binding.actor_type!=actor_type||binding.version!=contract.version||binding.directory!=contract.directory_hash{return fail(invalid("remote link contract mismatch"),job);}
  let known=self.links.links.iter().position(|link|link.caller.id()==job.caller&&link.binding==binding);
  if operation.kind==Kind::UnlinkRemote{
   let removed=known.is_some();if let Some(index)=known{self.links.links.remove(index);}
   result(job.effect,Some(Value::Bool(removed)),job.permit,ready);return Ok(());
  }
  if known.is_some(){result(job.effect,Some(Value::Bool(false)),job.permit,ready);return Ok(());}
  let caller=match owner.remote_link_actor(job.caller){Ok(caller)=>caller,Err(fault)=>return fail(fault,job)};
  let timeout=job.effect.deadline().map_or(Duration::from_secs(30),|at|at.saturating_duration_since(Instant::now())).min(Duration::from_secs(60));
  if timeout<Duration::from_millis(1){return fail(Fault::DeadlineExceeded,job);}
  let monitor=match remote.link_remote(&binding,job.caller,timeout){Ok(monitor)=>monitor,Err(error)=>return fail(invalid(error.to_string()),job)};
  let start=Arc::new(AtomicU8::new(0));let receipt=StartReceipt{state:Arc::clone(&start),committed:false};
  self.links.links.push(Link{caller,binding,monitor,start,publication:Some(Publication{effect:Some(job.effect),permit:Some(job.permit),receipt:Some(receipt)})});Ok(())
 }
 pub(super) fn sweep_links(&mut self,owner:&Owner,ready:&mut VecDeque<Ready>){
  let Some(remote)=self.remote.clone()else{return};
  self.links.signals.retain(|caller,_|owner.actor_live(*caller));self.links.waiting_flags.retain(|caller,_|owner.actor_live(*caller));
  let mut keep=vec![];
  for mut link in self.links.links.drain(..){
   if link.caller.is_closed()||link.start.load(Ordering::Acquire)==2||link.publication.as_ref().is_some_and(|p|p.effect.as_ref().is_some_and(|e|!e.is_pending())){continue;}
   let claim=link.monitor.try_claim().unwrap_or_default();
   if let Some(claim)=claim{
    let event=claim.event().clone();claim.commit();
    if owner.remote_link_exit(link.caller.id(),&event,false){
     let queue=self.links.signals.entry(link.caller.id()).or_insert_with(||Arc::new(RefMailbox::new(usize::MAX)));
     if queue.try_send(key(),event.clone()).is_err(){owner.remote_link_exit(link.caller.id(),&event,true);}
    }
    if let Some(mut publication)=link.publication.take(){
     if link.caller.is_closed(){continue;}
     let effect=publication.effect.take().unwrap();let permit=publication.permit.take().unwrap();drop(publication.receipt.take());
     result(effect,Some(Value::Bool(true)),permit,ready);
    }continue;
   }
   if link.publication.is_some()&&link.monitor.acknowledged(){
    let mut publication=link.publication.take().unwrap();let effect=publication.effect.take().unwrap();let permit=publication.permit.take().unwrap();let receipt=publication.receipt.take().unwrap();
    match effect.encode_result(Some(Value::Bool(true))){
     Ok(reply)=>ready.push_back(Ready{reply:Some(reply),_permit:permit,receipt:None,reference:None,start:Some(receipt),watch:None,link_exit:None}),
     Err((fault,effect,_))=>{effect.fail(fault);drop(receipt);}
    }
   }keep.push(link);
  }self.links.links=keep;
  let exports=self.links.exports.iter().map(|(address,actor)|(*address,Arc::clone(actor))).collect::<Vec<_>>();
  for(address,actor) in exports{
   if let Some(reason)=actor.exit_reason(){remote.unpublish_address(address,remote_reason(reason));self.links.exports.remove(&address);continue;}
   for _ in 0..128{
    match remote.try_claim_link_exit(address){
     Ok(Some(claim))=>{let event=claim.event().clone();self.links.signal(owner,actor.id(),event);claim.commit();},
     _=>break,
    }
   }
  }
  let mut waiting=vec![];
  for wait in self.links.waiting.drain(..){
   if !owner.actor_live(wait.caller)||!wait.effect.is_pending(){wait.effect.cancel_wait();continue;}
   let claim=self.links.signals.get(&wait.caller).and_then(|queue|queue.try_claim(key()).ok().flatten());
   if let Some(claim)=claim{
    if claim.value().arrived>wait.at{drop(claim);result(wait.effect,Some(Value::None),wait.permit,ready);continue;}
    let value=Value::Some(Box::new(event_value(claim.value())));let receipt=Receipt{claim:Some(claim),_guard:wait._guard};
    match wait.effect.encode_result(Some(value)){
     Ok(reply)=>ready.push_back(Ready{reply:Some(reply),_permit:wait.permit,receipt:None,reference:None,start:None,watch:None,link_exit:Some(receipt)}),
     Err((fault,effect,_))=>effect.fail(fault),
    }
   }else if Instant::now()>=wait.at{result(wait.effect,Some(Value::None),wait.permit,ready);}else{waiting.push(wait);}
  }self.links.waiting=waiting;
 }
}
