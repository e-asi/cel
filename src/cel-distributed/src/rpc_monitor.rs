//! Reserved one-shot latches, independent of the lossy diagnostic journal.
//! Network control never executes an Actor; a node loss is not actor death.
use super::*;
use std::collections::HashSet;
#[path="rpc_link.rs"] mod links;
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
#[repr(u8)]
pub enum RemoteExit{Normal=0,Stopped=1,Failed=2,Shutdown=3,NoProcess=4,Unpublished=5,Rejected=6}
impl RemoteExit{
 pub(super) fn from_code(code:u8)->Option<Self>{Some(match code{0=>Self::Normal,1=>Self::Stopped,2=>Self::Failed,3=>Self::Shutdown,4=>Self::NoProcess,5=>Self::Unpublished,6=>Self::Rejected,_=>return None})}
 pub fn name(self)->&'static str{match self{Self::Normal=>"normal",Self::Stopped=>"stopped",Self::Failed=>"failed",Self::Shutdown=>"shutdown",Self::NoProcess=>"noproc",Self::Unpublished=>"unpublished",Self::Rejected=>"rejected"}}
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum MonitorReason{Node(DownReason),Remote(RemoteExit),SetupTimeout}
impl MonitorReason{
 pub fn kind(self)->&'static str{match self{Self::Node(_)=>"node_down",Self::Remote(RemoteExit::Rejected)|Self::SetupTimeout=>"monitor_failed",Self::Remote(RemoteExit::Unpublished)=>"export_down",Self::Remote(_)=>"actor_down"}}
 pub fn name(self)->&'static str{match self{Self::Node(reason)=>reason_name(reason),Self::Remote(reason)=>reason.name(),Self::SetupTimeout=>"monitor_timeout"}}
}
#[derive(Clone,Debug)]
pub struct MonitorEvent{pub peer:NodeIdentity,pub connection_id:u64,pub target:Option<RemoteActor>,pub address_kind:&'static str,pub reason:MonitorReason,pub arrived:Instant}
#[derive(Clone,Copy,Debug)]
pub struct MonitorStats{pub local:usize,pub remote:usize}
#[derive(Default)]
struct Latch{event:Option<MonitorEvent>,claimed:bool,consumed:bool}
struct Slot{latch:Mutex<Latch>}
struct Local{
 peer:NodeIdentity,session:u64,packet:Option<Packet>,slot:Arc<Slot>,wake:Option<CompletionWaker>,deadline:Option<Instant>,
 sent:bool,writing:bool,acknowledged:bool,cancelled:bool,terminal:bool,remote_done:bool,cleanup_done:bool,exit:Option<RemoteExit>,
}
struct Remote{_peer:NodeName,session:u64,packet:Packet,ack_pending:bool,down:Option<RemoteExit>,identity:NodeIdentity,observer:Option<RemoteActor>,slot:Option<Arc<Slot>>,wake:Option<CompletionWaker>,ended:bool}
#[derive(Default)]
pub(super) struct Book{
 local:HashMap<Reference,Local>,
 remote:HashMap<(NodeName,u64,Reference),Remote>,
 local_by_peer:HashMap<NodeName,HashMap<u64,HashSet<Reference>>>,
 remote_by_peer:HashMap<NodeName,HashMap<u64,HashSet<Reference>>>,
}
impl Book{
 fn insert_local(&mut self,reference:Reference,local:Local){
  let name=local.peer.name.clone();
  let session=local.session;
  self.local.insert(reference,local);
  self.local_by_peer.entry(name).or_default().entry(session).or_default().insert(reference);
 }
 fn remove_local(&mut self,reference:&Reference)->Option<Local>{
  let local=self.local.remove(reference)?;
  if let Some(sessions)=self.local_by_peer.get_mut(&local.peer.name){
   if let Some(refs)=sessions.get_mut(&local.session){
    refs.remove(reference);
    if refs.is_empty(){sessions.remove(&local.session);}
   }
   if sessions.is_empty(){self.local_by_peer.remove(&local.peer.name);}
  }
  Some(local)
 }
 fn insert_remote(&mut self,key:(NodeName,u64,Reference),remote:Remote){
  let (ref name,session,reference)=key;
  self.remote_by_peer.entry(name.clone()).or_default().entry(session).or_default().insert(reference);
  self.remote.insert(key,remote);
 }
 fn remove_remote(&mut self,key:&(NodeName,u64,Reference))->Option<Remote>{
  let remote=self.remote.remove(key)?;
  if let Some(sessions)=self.remote_by_peer.get_mut(&key.0){
   if let Some(refs)=sessions.get_mut(&key.1){
    refs.remove(&key.2);
    if refs.is_empty(){sessions.remove(&key.1);}
   }
   if sessions.is_empty(){self.remote_by_peer.remove(&key.0);}
  }
  Some(remote)
 }
 fn local_refs(&self,name:&NodeName,session:u64)->Option<&HashSet<Reference>>{
  self.local_by_peer.get(name).and_then(|s|s.get(&session))
 }
 fn remote_refs(&self,name:&NodeName,session:u64)->Option<&HashSet<Reference>>{
  self.remote_by_peer.get(name).and_then(|s|s.get(&session))
 }
}
pub struct Monitor{shared:Weak<Shared>,reference:Reference,slot:Arc<Slot>}
impl Monitor{
 pub fn try_claim(&self)->Result<Option<MonitorClaim>,Error>{
  let mut latch=lock(&self.slot.latch);
  if latch.consumed{return Err(Error::Closed);}
if latch.claimed{return Err(Error::Full);}
  let Some(event)=latch.event.clone() else{return Ok(None)};
  latch.claimed=true;Ok(Some(MonitorClaim{shared:self.shared.clone(),reference:self.reference,slot:Arc::clone(&self.slot),event,committed:false,remote:None,recipient:None}))
 }
 pub fn consumed(&self)->bool{lock(&self.slot.latch).consumed}
 pub fn acknowledged(&self)->bool{self.shared.upgrade().is_some_and(|shared|lock(&shared.monitors).local.get(&self.reference).is_some_and(|local|local.acknowledged))}
 pub fn initialized(&self)->bool{self.shared.upgrade().is_some_and(|shared|lock(&shared.monitors).local.get(&self.reference).is_some_and(|local|local.acknowledged||local.terminal))}
}
impl Drop for Monitor{fn drop(&mut self){cancel(&self.shared,self.reference,&self.slot);}}
/// Failed/cancelled VM delivery restores the event. Only commit consumes it.
pub struct MonitorClaim{shared:Weak<Shared>,reference:Reference,slot:Arc<Slot>,event:MonitorEvent,committed:bool,remote:Option<(NodeName,u64,Reference)>,recipient:Option<RemoteActor>}
impl MonitorClaim{
 pub fn event(&self)->&MonitorEvent{&self.event}
 pub fn recipient(&self)->Option<RemoteActor>{self.recipient}
 pub fn commit(mut self){{
  let mut latch=lock(&self.slot.latch);latch.consumed=true;latch.claimed=false;latch.event=None;
 }self.committed=true;
  if let Some(key)=self.remote.take(){if let Some(shared)=self.shared.upgrade(){let mut book=lock(&shared.monitors);if book.remote.get(&key).is_some_and(|remote|remote.slot.as_ref().is_some_and(|slot|Arc::ptr_eq(slot,&self.slot))){book.remove_remote(&key);sync_count(&shared,&book);}}}
  else{cancel(&self.shared,self.reference,&self.slot);}
 }
}
impl Drop for MonitorClaim{fn drop(&mut self){if !self.committed{lock(&self.slot.latch).claimed=false;}}}
#[inline] fn sync_count(shared:&Shared,book:&Book){shared.monitor_entries.store(book.local.len()+book.remote.len(),Ordering::Release);}
fn notify(wakes:Vec<CompletionWaker>){for wake in wakes{let _=std::panic::catch_unwind(std::panic::AssertUnwindSafe(||wake()));}}
fn publish(local:&mut Local,reason:MonitorReason,wakes:&mut Vec<CompletionWaker>){
 if local.terminal||local.cancelled{return;}
 local.terminal=true;local.remote_done= !matches!(reason,MonitorReason::SetupTimeout);
 let target=local.packet.as_ref().map(|packet|packet.route);
 lock(&local.slot.latch).event=Some(MonitorEvent{peer:local.peer.clone(),connection_id:local.session,target,address_kind:if target.is_some(){"export"}else{"node"},reason,arrived:Instant::now()});
 if let Some(wake)=&local.wake{wakes.push(Arc::clone(wake));}
}
fn cancel(weak:&Weak<Shared>,reference:Reference,slot:&Arc<Slot>){
 let Some(shared)=weak.upgrade() else{return};
 let peer={
  let mut book=lock(&shared.monitors);let Some(local)=book.local.get_mut(&reference) else{return};
  if !Arc::ptr_eq(&local.slot,slot){return;}
  let peer=local.peer.name.clone();local.cancelled=true;
  if local.packet.is_none()||local.remote_done||local.cleanup_done||(!local.sent&&!local.writing){book.remove_local(&reference);sync_count(&shared,&book);}
  peer
 };
 if let Some(peer)=shared.peers.get(&peer){let _guard=lock(&peer.state);peer.changed.notify_all();}
}
impl Handle{
 pub fn monitor_stats(&self)->MonitorStats{let book=lock(&self.shared.monitors);MonitorStats{local:book.local.len(),remote:book.remote.len()}}
 /// Watch this exact current connection once. An already down configured
 /// peer produces an immediately latched NodeDown, never a future session.
 pub fn monitor_node(&self,name:&NodeName)->Result<Monitor,Error>{self.make_monitor(name,None,Duration::from_secs(30),None)}
 /// Monitor one explicit exported address, not its reusable export name.
 /// The returned monitor can initially be pending remote acknowledgement.
 pub fn monitor_remote(&self,binding:&Binding,timeout:Duration)->Result<Monitor,Error>{
  milliseconds(timeout)?;self.make_monitor(&binding.peer,Some(binding),timeout,None)
 }
 fn make_monitor(&self,name:&NodeName,binding:Option<&Binding>,timeout:Duration,observer:Option<RemoteActor>)->Result<Monitor,Error>{
  let peer=self.shared.peers.get(name).ok_or(Error::PeerMissing)?;let state=lock(&peer.state);
  if self.is_closed(){return Err(Error::Closed);}
  if let Some(binding)=binding{
   if state.health.down.is_some()||!state.lease.is_open()||binding.connection_id!=state.lease.connection_id()
    ||binding.address.owner!=state.lease.info().peer.id||binding.address.owner_epoch!=state.lease.info().peer.incarnation{return Err(Error::StaleBinding);}
  }
  let reference=Reference::fresh().map_err(|_|Error::Limit)?;
  let slot=Arc::new(Slot{latch:Mutex::new(Latch::default())});let wake=self.callback();
  let packet=binding.map(|binding|Packet{kind:if observer.is_some(){Kind::Link}else{Kind::Watch},reference,actor:binding.actor_type,version:binding.version,directory:binding.directory,handler:0,ttl:timeout.as_millis() as u32,route:binding.address,name:String::new(),
   body:observer.map_or_else(Vec::new,|actor|[actor.slot.to_le_bytes(),actor.generation.to_le_bytes()].concat()),trace:None});
  if let Some(packet)=&packet{wire::valid(packet)?;}
  let mut local=Local{peer:state.lease.info().peer.clone(),session:state.lease.connection_id(),deadline:packet.as_ref().map(|_|Instant::now()+timeout),
   packet,slot:Arc::clone(&slot),wake,sent:false,writing:false,acknowledged:binding.is_none(),cancelled:false,terminal:false,remote_done:false,cleanup_done:false,exit:None};
  let mut wakes=vec![];
  let mut book=lock(&self.shared.monitors);
  if let Some(reason)=state.health.down{publish(&mut local,MonitorReason::Node(reason),&mut wakes);}
  book.insert_local(reference,local);sync_count(&self.shared,&book);drop(book);drop(state);peer.changed.notify_all();notify(wakes);
  Ok(Monitor{shared:Arc::downgrade(&self.shared),reference,slot})
 }
 pub fn unpublish_with_reason(&self,name:&str,reason:RemoteExit){
  self.remove_export(name,None,reason)
 }
 fn remove_export(&self,name:&str,expected:Option<RemoteActor>,reason:RemoteExit){
  let mut exports=write_lock(&self.shared.exports);
  if expected.is_some_and(|address|exports.get(name).is_none_or(|export|export.binding.address!=address)){return;}
  let Some(export)=exports.remove(name) else{return};
  groups::forget(&self.shared,export.binding.address);
  let mut book=lock(&self.shared.monitors);
  for remote in book.remote.values_mut().filter(|remote|remote.packet.route==export.binding.address){remote.down=Some(reason);remote.ack_pending=false;}
  let ended_keys:Vec<_>=book.remote.iter().filter(|(_,remote)|remote.packet.route==export.binding.address&&remote.ended).map(|(k,_)|k.clone()).collect();for k in ended_keys{book.remove_remote(&k);}
  sync_count(&self.shared,&book);
  drop(book);drop(exports);for peer in self.shared.peers.values(){let _guard=lock(&peer.state);peer.changed.notify_all();}
 }
 /// Bound the graceful attempt to send already queued DOWN controls. A
 /// successful flush is a local write proof, never a remote receipt.
 pub fn flush_monitor_events(&self,timeout:Duration)->Result<(),Error>{
  if timeout>Duration::from_secs(2){return Err(Error::Limit);}let until=Instant::now()+timeout;
  loop{
   {let book=lock(&self.shared.monitors);if !book.remote.values().any(|remote|remote.down.is_some())&&!book.local.values().any(|local|local.exit.is_some()){return Ok(());}}
   if self.is_closed(){return Err(Error::Closed);}
if Instant::now()>=until{return Err(Error::Timeout);}
   thread::sleep(Duration::from_millis(2));
  }
 }
}
pub(super) fn peer_closed(shared:&Shared,name:&NodeName,session:u64,reason:DownReason){
 let mut wakes=vec![];let mut book=lock(&shared.monitors);
 let local_refs:Vec<Reference>=book.local_refs(name,session).map(|s|s.iter().copied().collect()).unwrap_or_default();
 let mut drop_local=Vec::new();
 for r in local_refs{
  if let Some(local)=book.local.get_mut(&r){
   publish(local,MonitorReason::Node(reason),&mut wakes);local.remote_done=true;local.writing=false;
   if local.cancelled{drop_local.push(r);}
  }
 }
 for r in drop_local{book.remove_local(&r);}
 let remote_refs:Vec<Reference>=book.remote_refs(name,session).map(|s|s.iter().copied().collect()).unwrap_or_default();
 let mut drop_remote=Vec::new();
 for r in remote_refs{
  let key=(name.clone(),session,r);
  if let Some(remote)=book.remote.get_mut(&key){
   if remote.observer.is_some()&&remote.down.is_none(){links::publish(remote,MonitorReason::Node(reason),&mut wakes);}
   if remote.observer.is_none()||remote.down.is_some(){drop_remote.push(key);}
  }
 }
 for k in drop_remote{book.remove_remote(&k);}
 sync_count(shared,&book);drop(book);notify(wakes);
}
fn matches(packet:&Packet,other:&Packet)->bool{
 packet.actor==other.actor&&packet.version==other.version&&packet.directory==other.directory&&packet.route==other.route
}
pub(super) fn receive(shared:&Shared,name:&NodeName,lease:&PeerLease,packet:Packet)->Result<(),Error>{
 let session=lease.connection_id();let peer=&shared.peers[name];let state=lock(&peer.state);
 if state.lease.connection_id()!=session||state.health.down.is_some(){return Err(Error::StaleBinding);}
 let mut wakes=vec![];
 if matches!(packet.kind,Kind::Watch|Kind::Unwatch|Kind::Link|Kind::Unlink|Kind::LinkExit){
  if packet.route.owner!=shared.local.id||packet.route.owner_epoch!=shared.local.incarnation{return Err(Error::Protocol);}
  let exports=read_lock(&shared.exports);let mut book=lock(&shared.monitors);let key=(name.clone(),session,packet.reference);
  if let Some(old)=book.remote.get(&key){
   if !matches(&old.packet,&packet){return Err(Error::Protocol);}
   let valid=match packet.kind{
    Kind::Watch|Kind::Link=>old.packet.kind==packet.kind&&old.packet.body==packet.body,
    Kind::Unwatch=>old.observer.is_none(),_=>old.observer.is_some(),
   };if !valid{return Err(Error::Protocol);}
  }
  if matches!(packet.kind,Kind::Unwatch|Kind::Unlink){book.remove_remote(&key);sync_count(shared,&book);}
  else if packet.kind==Kind::LinkExit{
   if let Some(remote)=book.remote.get_mut(&key){links::publish(remote,MonitorReason::Remote(RemoteExit::from_code(packet.body[0]).ok_or(Error::Protocol)?),&mut wakes);}
  }
  else if !book.remote.contains_key(&key){
   const MAX_REMOTE_MONITORS:usize=65_536;
   if book.remote.len()>=MAX_REMOTE_MONITORS{return Err(Error::Limit);}
   let export=exports.get_by_addr(&packet.route);
   let down=match export{
    Some(export) if export.binding.actor_type==packet.actor&&export.binding.version==packet.version&&export.binding.directory==packet.directory=>None,
    Some(_)=>Some(RemoteExit::Rejected),None=>Some(RemoteExit::NoProcess),
   };
   let observer=if packet.kind==Kind::Link{Some(RemoteActor{slot:u64::from_le_bytes(packet.body[..8].try_into().unwrap()),generation:u64::from_le_bytes(packet.body[8..].try_into().unwrap()),owner:lease.info().peer.id,owner_epoch:lease.info().peer.incarnation})}else{None};
   let slot=observer.map(|_|Arc::new(Slot{latch:Mutex::new(Latch::default())}));
   let wake=export.and_then(|export|export.wake.clone()).or_else(||lock(&shared.completion_waker).clone());
   book.insert_remote(key,Remote{_peer:name.clone(),session,packet,ack_pending:down.is_none(),down,identity:lease.info().peer.clone(),observer,slot,wake,ended:false});
   sync_count(shared,&book);
  }
 }else{
  let mut book=lock(&shared.monitors);
  if let Some(local)=book.local.get_mut(&packet.reference){
   if local.peer.name!=*name||local.session!=session{return Ok(());}
   let Some(expected)=&local.packet else{return Err(Error::Protocol)};
   if !matches(expected,&packet){return Err(Error::Protocol);}
   if matches!(packet.kind,Kind::Watched|Kind::Linked){
    if (packet.kind==Kind::Linked)!=(expected.kind==Kind::Link){return Err(Error::Protocol);}
    if !local.acknowledged{if let Some(wake)=&local.wake{wakes.push(Arc::clone(wake));}}
    local.acknowledged=true;local.deadline=None;
   }
   else{let reason=RemoteExit::from_code(packet.body[0]).ok_or(Error::Protocol)?;publish(local,MonitorReason::Remote(reason),&mut wakes);}
  }
 }
 drop(state);peer.changed.notify_all();notify(wakes);Ok(())
}
pub(super) fn bind_waker(shared:&Shared,address:RemoteActor,wake:Option<CompletionWaker>){
 let mut wakes=vec![];let mut book=lock(&shared.monitors);
 for remote in book.remote.values_mut().filter(|remote|remote.packet.route==address){
  remote.wake=wake.clone();if remote.ended{if let Some(wake)=&wake{wakes.push(Arc::clone(wake));}}
 }drop(book);notify(wakes);
}
enum Action{Watch(Reference,Packet),Unwatch(Reference,Packet),Ack((NodeName,u64,Reference),Packet),Down((NodeName,u64,Reference),Packet)}
fn action(book:&mut Book,name:&NodeName,session:u64)->Option<Action>{
 // Down/cleanup take precedence over new subscriptions, with an explicit
 // bounded number of control writes per writer turn.
 if let Some(refs)=book.remote_refs(name,session){
  for &r in refs{
   let key=(name.clone(),session,r);
   if let Some(remote)=book.remote.get(&key){
    if let Some(down)=remote.down{
     let mut packet=remote.packet.header();packet.kind=Kind::Down;packet.ttl=0;packet.body=vec![down as u8];
     return Some(Action::Down(key,packet));
    }
   }
  }
 }
 if let Some(refs)=book.local_refs(name,session){
  for &reference in refs{
   if let Some(local)=book.local.get(&reference){
    if local.packet.is_some()&&(local.cancelled||local.terminal)&&!local.remote_done&&!local.cleanup_done&&local.sent&&!local.writing{
     let original=local.packet.as_ref().unwrap();let mut packet=original.header();
     packet.kind=if original.kind==Kind::Link{if local.exit.is_some(){Kind::LinkExit}else{Kind::Unlink}}else{Kind::Unwatch};
     packet.ttl=0;if let Some(reason)=local.exit{packet.body=vec![reason as u8];}
     return Some(Action::Unwatch(reference,packet));
    }
   }
  }
 }
 if let Some(refs)=book.remote_refs(name,session){
  for &r in refs{
   let key=(name.clone(),session,r);
   if let Some(remote)=book.remote.get(&key){
    if remote.ack_pending{
     let mut packet=remote.packet.header();packet.kind=if remote.observer.is_some(){Kind::Linked}else{Kind::Watched};packet.ttl=0;
     return Some(Action::Ack(key,packet));
    }
   }
  }
 }
 let watch_ref=book.local_refs(name,session).and_then(|refs|{
  refs.iter().copied().find(|r|{
   book.local.get(r).is_some_and(|local|!local.cancelled&&!local.terminal&&!local.sent&&!local.writing&&local.packet.is_some())
  })
 });
 if let Some(reference)=watch_ref{
  let local=book.local.get_mut(&reference).unwrap();
  local.writing=true;
  return Some(Action::Watch(reference,local.packet.as_ref().unwrap().clone()));
 }
 None
}
pub(super) fn has_work(shared:&Shared,name:&NodeName,session:u64)->bool{
 if shared.monitor_entries.load(Ordering::Acquire)==0{return false;}
 let book=lock(&shared.monitors);
 let remote_work=book.remote_refs(name,session).is_some_and(|refs|{
  refs.iter().any(|&r|book.remote.get(&(name.clone(),session,r)).is_some_and(|rem|rem.ack_pending||rem.down.is_some()))
 });
 if remote_work{return true;}
 book.local_refs(name,session).is_some_and(|refs|{
  refs.iter().any(|r|book.local.get(r).is_some_and(|l|l.packet.is_some()&&!l.writing&&
   ((!l.cancelled&&!l.terminal&&!l.sent)||((l.cancelled||l.terminal)&&!l.remote_done&&!l.cleanup_done&&l.sent))))
 })
}
pub(super) fn tick(shared:&Shared,name:&NodeName,lease:&PeerLease)->bool{
 if shared.monitor_entries.load(Ordering::Acquire)==0{return true;}
 let session=lease.connection_id();let mut wakes=vec![];
 {
  let mut book=lock(&shared.monitors);
  let now=Instant::now();
  let local_refs:Vec<Reference>=book.local_refs(name,session).map(|s|s.iter().copied().collect()).unwrap_or_default();
  for r in local_refs{
   if let Some(local)=book.local.get_mut(&r){
    if !local.acknowledged&&local.deadline.is_some_and(|at|now>=at){
     publish(local,MonitorReason::SetupTimeout,&mut wakes);
    }
   }
  }
 }notify(wakes);
 for _ in 0..4{
  let next=action(&mut lock(&shared.monitors),name,session);let Some(next)=next else{break};
  let packet=match &next{Action::Watch(_,p)|Action::Unwatch(_,p)|Action::Ack(_,p)|Action::Down(_,p)=>p};
  let payload=match wire::encode(packet){Ok(payload)=>payload,Err(_)=>{health::close_peer(shared,name,session,DownReason::ProtocolError);return false;}};
  let message=Message{origin:shared.local.id,destination:control(&lease.info().peer),type_id:packet.actor,wire_version:packet.version,request_id:u128::from(packet.reference.parts()[2]),flags:0,payload};
  if let Err(error)=lease.send(&message){health::close_peer(shared,name,session,health::transport_reason(&error));return false;}
  let mut book=lock(&shared.monitors);
  match next{
   Action::Watch(reference,_)=>if let Some(local)=book.local.get_mut(&reference){local.writing=false;local.sent=true;},
   Action::Unwatch(reference,_)=>{let drop_now=if let Some(local)=book.local.get_mut(&reference){local.cleanup_done=true;local.cancelled}else{false};if drop_now{book.remove_local(&reference);sync_count(shared,&book);}},
   Action::Ack(key,_)=>if let Some(remote)=book.remote.get_mut(&key){remote.ack_pending=false;},
   Action::Down(key,_)=>{book.remove_remote(&key);sync_count(shared,&book);},
  }
 }true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NodeId;

    fn test_packet(kind: Kind, reference: Reference, route: RemoteActor) -> Packet {
        Packet {
            kind,
            reference,
            actor: 7,
            version: 1,
            directory: [1u8; 32],
            handler: 0,
            ttl: 1000,
            route,
            name: String::new(),
            body: Vec::new(),
            trace: None,
        }
    }

    #[test]
    fn rpc_monitor_action_priority_and_per_peer_isolation() {
        let mut book = Book::default();
        let target_name = NodeName::parse("peer-target@localhost").unwrap();
        let target_session = 42u64;
        let route = RemoteActor { slot: 1, generation: 1, owner: NodeId([9u8; 16]), owner_epoch: 1 };

        // Populate 64 background peers to verify action() isolates per-peer/session work cleanly.
        for i in 0..64u16 {
            let name = NodeName::parse(&format!("peer-{i}@localhost")).unwrap();
            let r_rem = Reference::fresh().unwrap();
            book.insert_remote(
                (name.clone(), 1, r_rem),
                Remote {
                    _peer: name.clone(),
                    session: 1,
                    packet: test_packet(Kind::Watch, r_rem, route),
                    ack_pending: true,
                    down: None,
                    identity: NodeIdentity { name: name.clone(), id: NodeId((u128::from(i) + 100).to_le_bytes()), incarnation: 1 },
                    observer: None,
                    slot: None,
                    wake: None,
                    ended: false,
                },
            );
            let r_loc = Reference::fresh().unwrap();
            book.insert_local(
                r_loc,
                Local {
                    peer: NodeIdentity { name, id: NodeId((u128::from(i) + 100).to_le_bytes()), incarnation: 1 },
                    session: 1,
                    packet: Some(test_packet(Kind::Watch, r_loc, route)),
                    slot: Arc::new(Slot { latch: Mutex::new(Latch::default()) }),
                    wake: None,
                    deadline: None,
                    sent: false,
                    writing: false,
                    acknowledged: false,
                    cancelled: false,
                    terminal: false,
                    remote_done: false,
                    cleanup_done: false,
                    exit: None,
                },
            );
        }

        // Add all 4 action classes for `target_name` on `target_session`:
        // 1) Remote Down, 2) Local Unwatch, 3) Remote Ack, 4) Local Watch.
        let ref_down = Reference::fresh().unwrap();
        let ref_ack = Reference::fresh().unwrap();
        let ref_unwatch = Reference::fresh().unwrap();
        let ref_watch = Reference::fresh().unwrap();
        let target_id = NodeIdentity { name: target_name.clone(), id: NodeId(999u128.to_le_bytes()), incarnation: 1 };

        book.insert_remote(
            (target_name.clone(), target_session, ref_down),
            Remote {
                _peer: target_name.clone(),
                session: target_session,
                packet: test_packet(Kind::Watch, ref_down, route),
                ack_pending: false,
                down: Some(RemoteExit::Failed),
                identity: target_id.clone(),
                observer: None,
                slot: None,
                wake: None,
                ended: false,
            },
        );
        book.insert_remote(
            (target_name.clone(), target_session, ref_ack),
            Remote {
                _peer: target_name.clone(),
                session: target_session,
                packet: test_packet(Kind::Watch, ref_ack, route),
                ack_pending: true,
                down: None,
                identity: target_id.clone(),
                observer: None,
                slot: None,
                wake: None,
                ended: false,
            },
        );
        book.insert_local(
            ref_unwatch,
            Local {
                peer: target_id.clone(),
                session: target_session,
                packet: Some(test_packet(Kind::Watch, ref_unwatch, route)),
                slot: Arc::new(Slot { latch: Mutex::new(Latch::default()) }),
                wake: None,
                deadline: None,
                sent: true,
                writing: false,
                acknowledged: true,
                cancelled: true,
                terminal: false,
                remote_done: false,
                cleanup_done: false,
                exit: None,
            },
        );
        book.insert_local(
            ref_watch,
            Local {
                peer: target_id,
                session: target_session,
                packet: Some(test_packet(Kind::Watch, ref_watch, route)),
                slot: Arc::new(Slot { latch: Mutex::new(Latch::default()) }),
                wake: None,
                deadline: None,
                sent: false,
                writing: false,
                acknowledged: false,
                cancelled: false,
                terminal: false,
                remote_done: false,
                cleanup_done: false,
                exit: None,
            },
        );

        // Priority 1: Down
        match action(&mut book, &target_name, target_session) {
            Some(Action::Down(key, pkt)) => {
                assert_eq!(key.2, ref_down);
                assert_eq!(pkt.kind, Kind::Down);
                assert_eq!(pkt.body, vec![RemoteExit::Failed as u8]);
                book.remove_remote(&key);
            }
            other => panic!("expected Down first, got {}", other.is_some()),
        }
        // Priority 2: Unwatch cleanup
        match action(&mut book, &target_name, target_session) {
            Some(Action::Unwatch(r, pkt)) => {
                assert_eq!(r, ref_unwatch);
                assert_eq!(pkt.kind, Kind::Unwatch);
                book.remove_local(&r);
            }
            other => panic!("expected Unwatch second, got {}", other.is_some()),
        }
        // Priority 3: Ack
        match action(&mut book, &target_name, target_session) {
            Some(Action::Ack(key, pkt)) => {
                assert_eq!(key.2, ref_ack);
                assert_eq!(pkt.kind, Kind::Watched);
                book.remote.get_mut(&key).unwrap().ack_pending = false;
            }
            other => panic!("expected Ack third, got {}", other.is_some()),
        }
        // Priority 4: Watch (sets writing=true)
        match action(&mut book, &target_name, target_session) {
            Some(Action::Watch(r, pkt)) => {
                assert_eq!(r, ref_watch);
                assert_eq!(pkt.kind, Kind::Watch);
                let l = book.local.get_mut(&r).unwrap();
                assert!(l.writing);
                l.writing = false;
                l.sent = true;
            }
            other => panic!("expected Watch fourth, got {}", other.is_some()),
        }
        // Exhausted for target_peer; all 64 background peers remain untouched.
        assert!(action(&mut book, &target_name, target_session).is_none());
        assert_eq!(book.local.len(), 64 + 1);
        assert_eq!(book.remote.len(), 64 + 1);
    }

    #[test]
    fn rpc_monitor_peer_index_consistency_and_setup_timeout() {
        let mut book = Book::default();
        let peer_a = NodeName::parse("peer-a@localhost").unwrap();
        let peer_b = NodeName::parse("peer-b@localhost").unwrap();
        let route = RemoteActor { slot: 2, generation: 1, owner: NodeId([7u8; 16]), owner_epoch: 1 };

        let r_a1 = Reference::fresh().unwrap();
        let r_a2 = Reference::fresh().unwrap();
        let r_b1 = Reference::fresh().unwrap();
        let past = Instant::now() - Duration::from_secs(1);

        let make_local = |name: &NodeName, session: u64, r: Reference, deadline: Option<Instant>| Local {
            peer: NodeIdentity { name: name.clone(), id: NodeId(1u128.to_le_bytes()), incarnation: 1 },
            session,
            packet: Some(test_packet(Kind::Watch, r, route)),
            slot: Arc::new(Slot { latch: Mutex::new(Latch::default()) }),
            wake: None,
            deadline,
            sent: true,
            writing: false,
            acknowledged: false,
            cancelled: false,
            terminal: false,
            remote_done: false,
            cleanup_done: false,
            exit: None,
        };

        book.insert_local(r_a1, make_local(&peer_a, 10, r_a1, Some(past)));
        book.insert_local(r_a2, make_local(&peer_a, 10, r_a2, None));
        book.insert_local(r_b1, make_local(&peer_b, 20, r_b1, Some(past)));
        assert_eq!(book.local_refs(&peer_a, 10).map_or(0, |s| s.len()), 2);
        assert_eq!(book.local_refs(&peer_b, 20).map_or(0, |s| s.len()), 1);

        // Simulate tick()'s per-peer deadline sweep on (peer_a, 10): only r_a1 times out, peer_b untouched.
        let now = Instant::now();
        let mut wakes = Vec::new();
        let local_refs: Vec<Reference> = book.local_refs(&peer_a, 10).unwrap().iter().copied().collect();
        for r in local_refs {
            if let Some(local) = book.local.get_mut(&r) {
                if !local.acknowledged && local.deadline.is_some_and(|at| now >= at) {
                    publish(local, MonitorReason::SetupTimeout, &mut wakes);
                }
            }
        }
        assert!(book.local[&r_a1].terminal, "expired local monitor must become terminal");
        assert!(!book.local[&r_a2].terminal, "non-expired monitor must remain active");
        assert!(!book.local[&r_b1].terminal, "other peer monitor must remain untouched");

        // Removing local entries cleans up local_by_peer index cleanly.
        book.remove_local(&r_a1);
        assert_eq!(book.local_refs(&peer_a, 10).map_or(0, |s| s.len()), 1);
        book.remove_local(&r_a2);
        assert!(book.local_refs(&peer_a, 10).is_none(), "empty peer bucket must be removed from local_by_peer");
        assert_eq!(book.local_refs(&peer_b, 20).map_or(0, |s| s.len()), 1);
    }
}
