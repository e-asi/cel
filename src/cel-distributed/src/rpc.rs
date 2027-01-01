//! Bounded, generation-fenced Actor messages over handshake-authenticated TCP.
//! Session replacement never reroutes an old reference or replays work.
use std::collections::{BTreeMap,BTreeSet,HashMap,VecDeque};
use std::sync::{Arc,Weak,Mutex,MutexGuard,Condvar,mpsc::{self,SyncSender,Receiver,TryRecvError,TrySendError}};
use std::sync::atomic::{AtomicBool,AtomicU64,AtomicUsize,Ordering};
use std::thread::{self,JoinHandle};
use std::time::{Duration,Instant};
use crate::{Message,RemoteActor,node::{NodeIdentity,NodeName,NodeEvent,DownReason},manager::PeerLease};
use cel_mailbox::Reference;
#[path="rpc_wire.rs"] mod wire;
#[path="rpc_health.rs"] mod health;
#[path="rpc_credit.rs"] mod credit;
#[path="rpc_io.rs"] mod io;
#[path="rpc_completion.rs"] mod completion;
#[path="rpc_inbox.rs"] mod inbox;
#[path="rpc_driver.rs"] mod driver;
pub(crate) use io::WriteCompletion;
#[path="rpc_monitor.rs"] mod monitor;
#[path="rpc_groups.rs"] mod groups;
#[path="rpc_pg.rs"] pub mod pg;
#[path="rpc_export_upgrade.rs"] mod export_upgrade;
#[path="rpc_release.rs"] mod release_control;
pub use export_upgrade::{ExportUpdate,ExportUpdateError};
pub use monitor::{Monitor,MonitorClaim,MonitorEvent,MonitorReason,MonitorStats,RemoteExit};
#[cfg(test)]
#[path="rpc_flow_tests.rs"] mod flow_tests;
pub use health::{LivenessConfig,PeerInfo,reason_name};
pub use credit::{CreditConfig,BatchConfig};
pub use crate::transport::reactor::Stats as ReactorStats;
use wire::{Packet,Kind};
pub const MAX_BODY:usize=wire::MAX_BODY;
const BYTE_BUDGET:usize=64*1024*1024;
const DEFAULT_CALL_RESERVE:usize=4*1024;
const CAPACITY:usize=65536;
// Reserve a bounded ingress slot for each advertised request frame.
// The independent 64MiB payload budget is unchanged.
fn incoming_capacity(config:&CreditConfig,peers:usize)->usize{(config.frames as usize).saturating_mul(peers).max(1)}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Error{Closed,Full,Limit,Protocol,PeerMissing,StaleBinding,UnknownExport,Schema,Timeout,NotSent,DeliveryUnknown,Thread}
impl std::fmt::Display for Error{fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{write!(f,"remote RPC: {self:?}")}}
impl std::error::Error for Error{}
fn lock<T>(value:&Mutex<T>)->MutexGuard<'_,T>{value.lock().unwrap_or_else(|error|error.into_inner())}
struct ExportStore{
 snap:arc_swap::ArcSwap<ExportTable>,
 writer:Mutex<()>,
}
impl Default for ExportStore{
 fn default()->Self{
  Self{snap:arc_swap::ArcSwap::from_pointee(ExportTable::default()),writer:Mutex::new(())}
 }
}
struct ExportWriteGuard<'a>{
 store:&'a ExportStore,
 _guard:MutexGuard<'a,()>,
 working:Option<ExportTable>,
}
impl std::ops::Deref for ExportWriteGuard<'_>{
 type Target=ExportTable;
 #[inline] fn deref(&self)->&ExportTable{self.working.as_ref().unwrap()}
}
impl std::ops::DerefMut for ExportWriteGuard<'_>{
 #[inline] fn deref_mut(&mut self)->&mut ExportTable{self.working.as_mut().unwrap()}
}
impl Drop for ExportWriteGuard<'_>{
 fn drop(&mut self){
  if let Some(next)=self.working.take(){
   self.store.snap.store(Arc::new(next));
  }
 }
}
#[inline]
fn read_lock(store:&ExportStore)->arc_swap::Guard<Arc<ExportTable>>{store.snap.load()}
#[inline]
fn write_lock(store:&ExportStore)->ExportWriteGuard<'_>{
 let g=lock(&store.writer);
 let cur=(**store.snap.load()).clone();
 ExportWriteGuard{store,_guard:g,working:Some(cur)}
}

struct PeerDirectory{
 entries:Box<[(NodeName,Peer)]>,
 by_name:HashMap<NodeName,usize>,
}
impl PeerDirectory{
 fn from_btree(map:BTreeMap<NodeName,Peer>)->Self{
  let entries:Box<[(NodeName,Peer)]>=map.into_iter().collect::<Vec<_>>().into_boxed_slice();
  let mut by_name=HashMap::with_capacity(entries.len()*2);
  for (i,(name,_)) in entries.iter().enumerate(){
   by_name.insert(name.clone(),i);
  }
  Self{entries,by_name}
 }
 #[inline] fn len(&self)->usize{self.entries.len()}
 #[inline] fn contains_key(&self,name:&NodeName)->bool{self.by_name.contains_key(name)}
 #[inline] fn get(&self,name:&NodeName)->Option<&Peer>{self.by_name.get(name).map(|&i|&self.entries[i].1)}
 #[inline] fn iter(&self)->PeerDirIter<'_>{PeerDirIter(self.entries.iter())}
 #[inline] fn values(&self)->impl Iterator<Item=&Peer>{self.entries.iter().map(|(_,p)|p)}
}
struct PeerDirIter<'a>(std::slice::Iter<'a,(NodeName,Peer)>);
impl<'a> Iterator for PeerDirIter<'a>{
 type Item=(&'a NodeName,&'a Peer);
 #[inline] fn next(&mut self)->Option<Self::Item>{self.0.next().map(|(n,p)|(n,p))}
}
impl<'a> IntoIterator for &'a PeerDirectory{
 type Item=(&'a NodeName,&'a Peer);
 type IntoIter=PeerDirIter<'a>;
 #[inline] fn into_iter(self)->PeerDirIter<'a>{self.iter()}
}
impl std::ops::Index<&NodeName> for PeerDirectory{
 type Output=Peer;
 #[inline] fn index(&self,name:&NodeName)->&Peer{self.get(name).expect("known peer")}
}
fn valid_name(name:&str)->bool{!name.is_empty()&&name.len()<=wire::MAX_NAME_BYTES&&!name.chars().any(char::is_control)}
struct Bytes{used:Arc<AtomicUsize>,size:usize,budget:usize}
impl Bytes{
 fn reserve(used:&Arc<AtomicUsize>,size:usize,budget:usize)->Result<Self,Error>{used.try_update(Ordering::AcqRel,Ordering::Acquire,|n|n.checked_add(size).filter(|n|*n<=budget)).map_err(|_|Error::Full)?;Ok(Self{used:Arc::clone(used),size,budget})}
 fn settle(&mut self,actual:usize)->Result<(),Error>{
  if actual>self.size{
   let delta=actual-self.size;
   self.used.try_update(Ordering::AcqRel,Ordering::Acquire,|n|n.checked_add(delta).filter(|n|*n<=self.budget)).map_err(|_|Error::Full)?;
   self.size=actual;
  }else if actual<self.size{
   self.used.fetch_sub(self.size-actual,Ordering::AcqRel);
   self.size=actual;
  }
  Ok(())
 }
}
impl Drop for Bytes{fn drop(&mut self){self.used.fetch_sub(self.size,Ordering::AcqRel);}}
#[derive(Clone,Debug,PartialEq,Eq,Hash)]
pub struct Binding{pub peer:NodeName,pub connection_id:u64,pub address:RemoteActor,pub actor_type:u128,pub version:u32,pub directory:[u8;32]}
pub fn parse_release_id(text:&str)->Result<[u8;32],Error>{
 if text.len()!=64{return Err(Error::Protocol);}let mut out=[0;32];
 let digit=|b|match b{b'0'..=b'9'=>Some(b-b'0'),b'a'..=b'f'=>Some(b-b'a'+10),b'A'..=b'F'=>Some(b-b'A'+10),_=>None};
 for(i,pair)in text.as_bytes().as_chunks::<2>().0.iter().enumerate(){out[i]=digit(pair[0]).zip(digit(pair[1])).map(|(a,b)|a*16+b).ok_or(Error::Protocol)?;}
 if out==[0;32]{Err(Error::Protocol)}else{Ok(out)}
}
#[derive(Debug)]
pub enum Answer{Found(Binding),Reply(Vec<u8>),Stopped(bool),GroupChanged(bool),Members(Vec<Binding>),Rejected(String),Release(crate::release::Reply)}
pub struct Completion{result:Result<Answer,Error>,_bytes:Bytes,_credit:Option<CreditCustody>,ready_at:crate::perf::Marker}
impl Completion{pub fn into_result(self)->Result<Answer,Error>{self.result}}
pub type CompletionWaker=Arc<dyn Fn()+Send+Sync>;
struct Waiting{peer:NodeName,session:u64,packet:Packet,at:Instant,alive:Arc<completion::Cell<Completion>>,sender:completion::Sender<Completion>,bytes:Bytes,reply_limit:usize,wake:Option<CompletionWaker>,active:QueueSlot}
struct QueueSlot{used:Arc<AtomicUsize>}
impl Drop for QueueSlot{fn drop(&mut self){self.used.fetch_sub(1,Ordering::AcqRel);}}
struct Write{session:u64,reference:Option<Reference>,message:Message,alive:Option<Arc<completion::Cell<Completion>>>,ack:Option<completion::Sender<Result<(),Error>>>,_bytes:Bytes,_slot:Option<QueueSlot>,_order:QueueSlot,_credit:Option<ReceiveCredit>,queued_at:crate::perf::Marker}
struct PeerState{lease:Arc<PeerLease>,health:health::Health,credit:credit::Credit,responses:credit::Credit,down_published:bool,attempts:u64,reconnects:u64,retry_at:Option<Instant>,retry_error:Option<&'static str>,batch_until:Option<Instant>,writer_parked:bool,initial_credit_sent:bool,write_queue:VecDeque<Write>}
struct WriterShardWake{mu:Mutex<()>,cv:Condvar,epoch:AtomicU64}
impl WriterShardWake{
 fn new()->Self{Self{mu:Mutex::new(()),cv:Condvar::new(),epoch:AtomicU64::new(0)}}
 #[inline] fn notify(&self){self.epoch.fetch_add(1,Ordering::AcqRel);let _g=lock(&self.mu);self.cv.notify_one();}
}
#[derive(Clone)]
struct WriterWake(Arc<WriterShardWake>);
impl WriterWake{
 #[inline] fn notify_all(&self){self.0.notify();}
 #[inline] fn notify_one(&self){self.0.notify();}
}
struct Peer{state:Mutex<PeerState>,changed:WriterWake,controls:SyncSender<health::Control>,queued:Arc<AtomicUsize>,writes:Arc<AtomicUsize>,active:Arc<AtomicUsize>,reactor:usize,ingress:usize}
#[derive(Clone)]
struct Export{binding:Binding,handlers:BTreeSet<u32>,owner:Option<u64>,wake:Option<CompletionWaker>}
pub struct ExportSpec{pub name:String,pub actor_type:u128,pub version:u32,pub directory:[u8;32],pub handlers:BTreeSet<u32>}
struct EventLog{queue:VecDeque<NodeEvent>,dropped:u64}
impl EventLog{
 fn push(&mut self,event:NodeEvent){if self.queue.len()==128{self.queue.pop_front();self.dropped=self.dropped.saturating_add(1);}self.queue.push_back(event);}
}
/// Diagnostic journal; overflow is explicit. Correctness uses fenced state,
/// not this bounded journal, and Actor monitor delivery is a separate API.
pub struct EventBatch{pub events:Vec<NodeEvent>,pub dropped:u64}
fn adaptive_waiting_shards()->usize{
 let workers=cel_memory::topology::scheduler_count();
 if workers<=1{1}else{cel_memory::topology::shards_for_workers(workers,2,8)}
}
#[derive(Default)]
struct FastRefHasher(u64);
impl std::hash::Hasher for FastRefHasher{
 #[inline] fn finish(&self)->u64{self.0}
 #[inline] fn write(&mut self,bytes:&[u8]){for &b in bytes{self.0=(self.0.rotate_left(5)^(b as u64)).wrapping_mul(0x517cc1b727220a95);}}
 #[inline] fn write_u64(&mut self,i:u64){self.0=(self.0.rotate_left(5)^i).wrapping_mul(0x517cc1b727220a95);}
}
type FastRefMap<V>=HashMap<Reference,V,std::hash::BuildHasherDefault<FastRefHasher>>;
struct WaitingShardState{
 map:FastRefMap<Waiting>,
 quota:usize,
}
#[repr(align(64))]
struct WaitingShard{
 state:Mutex<WaitingShardState>,
}
struct WaitingTable{
 shards:Box<[WaitingShard]>,
 shard_mask:usize,
 rebalance:Mutex<()>,
}
impl WaitingTable{
 fn new()->Self{
  let count=adaptive_waiting_shards();
  let base=CAPACITY/count;
  let rem=CAPACITY%count;
  let shards=(0..count).map(|i|WaitingShard{
   state:Mutex::new(WaitingShardState{map:HashMap::default(),quota:base+usize::from(i<rem)}),
  }).collect::<Vec<_>>().into_boxed_slice();
  Self{shards,shard_mask:count-1,rebalance:Mutex::new(())}
 }
 #[inline]
 fn shard_idx(&self,reference:Reference)->usize{
  let serial=reference.parts()[2];
  let h=serial.wrapping_mul(0x9e37_79b9_7f4a_7c15);
  ((h^(h>>32)) as usize)&self.shard_mask
 }
 #[inline]
 fn lock_shard(&self,reference:Reference)->MutexGuard<'_,WaitingShardState>{
  lock(&self.shards[self.shard_idx(reference)].state)
 }
 fn steal_quota(&self,target_idx:usize)->usize{
  let _guard=lock(&self.rebalance);
  let mut stolen=0usize;
  for idx in 0..self.shards.len(){
   if idx==target_idx{continue;}
   let mut other=lock(&self.shards[idx].state);
   let slack=other.quota.saturating_sub(other.map.len());
   if slack>0{
    let take=slack.div_ceil(2);
    other.quota-=take;
    stolen+=take;
   }
  }
  if stolen>0{
   lock(&self.shards[target_idx].state).quota+=stolen;
  }
  stolen
 }
 fn insert(&self,reference:Reference,value:Waiting)->Result<(),Error>{
  let idx=self.shard_idx(reference);
  let mut state=loop{
   let state=lock(&self.shards[idx].state);
   if state.map.contains_key(&reference){return Err(Error::Full);}
   if state.map.len()<state.quota{break state;}
   drop(state);
   if self.steal_quota(idx)==0{return Err(Error::Full);}
  };
  state.map.insert(reference,value);
  Ok(())
 }
 fn remove_if(&self,reference:Reference,pred:impl FnOnce(&Waiting)->bool)->Option<Waiting>{
  let mut state=self.lock_shard(reference);
  if state.map.get(&reference).is_some_and(pred){state.map.remove(&reference)}else{None}
 }
 fn drain_matching(&self,mut pred:impl FnMut(&Waiting)->bool)->Vec<Waiting>{
  let mut out=Vec::new();
  for shard in &self.shards{
   let mut state=lock(&shard.state);
   let ids:Vec<Reference>=state.map.iter().filter(|(_,v)|pred(v)).map(|(id,_)|*id).collect();
   for id in ids{
    if let Some(v)=state.map.remove(&id){out.push(v);}
   }
  }
  out
 }
 fn min_deadline_for_peer(&self,name:&NodeName)->Option<Instant>{
  let mut best:Option<Instant>=None;
  for shard in &self.shards{
   let state=lock(&shard.state);
   for entry in state.map.values(){
    if &entry.peer==name{
     best=Some(best.map_or(entry.at,|cur|cur.min(entry.at)));
    }
   }
  }
  best
 }
 #[cfg(test)]
 fn is_empty(&self)->bool{self.shards.iter().all(|s|lock(&s.state).map.is_empty())}
 #[cfg(test)]
 fn remove_raw(&self,reference:Reference)->Option<Waiting>{
  self.lock_shard(reference).map.remove(&reference)
 }
}
#[derive(Clone,Default)]
struct ExportTable{
 by_name:HashMap<String,Export>,
 by_addr:HashMap<RemoteActor,String>,
}
impl ExportTable{
 fn get(&self,name:&str)->Option<&Export>{self.by_name.get(name)}
 fn get_mut(&mut self,name:&str)->Option<&mut Export>{self.by_name.get_mut(name)}
 fn get_by_addr(&self,addr:&RemoteActor)->Option<&Export>{self.by_addr.get(addr).and_then(|n|self.by_name.get(n))}
 fn get_by_addr_mut(&mut self,addr:&RemoteActor)->Option<&mut Export>{self.by_addr.get(addr).cloned().and_then(|n|self.by_name.get_mut(&n))}
 fn name_by_addr(&self,addr:&RemoteActor)->Option<&String>{self.by_addr.get(addr)}
 fn contains_key(&self,name:&str)->bool{self.by_name.contains_key(name)}
 fn insert(&mut self,name:String,export:Export){
  let new_addr=export.binding.address;
  if let Some(old)=self.by_name.insert(name.clone(),export){
   if old.binding.address!=new_addr{self.by_addr.remove(&old.binding.address);}
  }
  self.by_addr.insert(new_addr,name);
 }
 fn remove(&mut self,name:&str)->Option<Export>{
  let removed=self.by_name.remove(name)?;
  self.by_addr.remove(&removed.binding.address);
  Some(removed)
 }
 fn clear(&mut self){self.by_name.clear();self.by_addr.clear();}
 fn values(&self)->std::collections::hash_map::Values<'_,String,Export>{self.by_name.values()}
}
struct Shared{local:NodeIdentity,peers:PeerDirectory,waiting:WaitingTable,exports:ExportStore,incoming:Vec<inbox::Sender<Incoming>>,closed:AtomicBool,
 liveness:LivenessConfig,credit:CreditConfig,batch:BatchConfig,events:Mutex<EventLog>,completion_waker:Mutex<Option<CompletionWaker>>,
 request_bytes:Arc<AtomicUsize>,write_bytes:Arc<AtomicUsize>,incoming_bytes:Arc<AtomicUsize>,byte_budget:usize,monitors:Mutex<monitor::Book>,monitor_entries:AtomicUsize,groups:Mutex<groups::Book>,pg:pg::Source,
 reactors:Vec<crate::transport::reactor::Handle>,drivers:Vec<Arc<driver::Driver>>,direct:AtomicU64,queued:AtomicU64,release_peers:Mutex<BTreeSet<NodeName>>}
#[derive(Clone,Copy,Debug)]
pub struct HandoffStats{pub direct_submissions:u64,pub queued_submissions:u64,pub idle_socket_completions:u64}
#[derive(Clone)] pub struct Handle{shared:Arc<Shared>,wake:Option<CompletionWaker>}
/// Metadata-only view; keeping this observer never retains peer leases,
/// sockets, reactor callbacks, exports or pending calls.
#[derive(Clone)]
pub struct Observer{shared:Weak<Shared>,local:NodeIdentity}
pub struct DiagnosticSnapshot{pub local:NodeIdentity,pub closed:bool,pub peers:Vec<PeerInfo>,pub exports:Vec<Binding>,pub reactor:Option<ReactorStats>,pub incoming_slots:usize}
impl Observer{
 pub fn snapshot(&self)->DiagnosticSnapshot{
  let Some(shared)=self.shared.upgrade()else{return DiagnosticSnapshot{local:self.local.clone(),closed:true,peers:vec![],exports:vec![],reactor:None,incoming_slots:0}};
  let handle=Handle{shared,wake:None};DiagnosticSnapshot{local:self.local.clone(),closed:handle.is_closed(),peers:handle.peer_states(),exports:handle.exported_bindings(),reactor:Some(handle.reactor_stats()),incoming_slots:handle.incoming_slots()}
 }
}
pub struct Pending{shared:Arc<Shared>,reference:Reference,receiver:completion::Receiver<Completion>,at:Instant,alive:Arc<completion::Cell<Completion>>,reactor:usize}
impl Pending{
 fn remove(&self){let _=self.shared.waiting.remove_if(self.reference,|entry|Arc::ptr_eq(&entry.alive,&self.alive));}
 pub fn poll(&mut self)->Result<Option<Completion>,Error>{match self.receiver.try_recv(){
  Ok(value)=>{value.ready_at.record(crate::perf::Stage::CallerWake);Ok(Some(value))},Err(TryRecvError::Disconnected)=>Err(Error::DeliveryUnknown),Err(TryRecvError::Empty)=>{
   if Instant::now()>=self.at{self.remove();self.alive.store(false,Ordering::Release);Err(Error::Timeout)}else{Ok(None)}
  }
 }}
 /// Consume one pending call with a bounded blocking wait. Blocking callers
 /// can drive their own reactor shard; async schedulers should use poll.
 /// A wait timeout drops/cancels this local pending operation, without replay.
 pub fn wait(mut self,timeout:Duration)->Result<Completion,Error>{
  if timeout>Duration::from_secs(60){return Err(Error::Limit);}
  let deadline=self.at.min(Instant::now()+timeout);self.alive.begin_blocking();
  loop {
   if let Some(value)=self.poll()?{return Ok(value);}
   let shared = &self.shared;
   let driver = &shared.drivers[self.reactor];
   if shared.closed.load(Ordering::Acquire){return Err(Error::DeliveryUnknown);}
   let remaining=deadline.saturating_duration_since(Instant::now());if remaining.is_zero(){return Err(Error::Timeout);}
   let ready = || self.receiver.published() || shared.closed.load(Ordering::Acquire);
   let serial = driver.eligible
    && shared.peers.values().next().is_some_and(|peer| peer.active.load(Ordering::Acquire) == 1)
    && driver.serial(shared);
   let drove = if serial {
    driver.try_poll_until(shared, remaining, ready)?
   } else {
    driver.try_poll_ready(shared, ready)?
   };
   if drove { continue; }
   driver.yield_idle_background();
   return match self.receiver.recv_deadline(deadline){
    Ok(value)=>{value.ready_at.record(crate::perf::Stage::CallerWake);Ok(value)},
    Err(mpsc::RecvTimeoutError::Timeout)=>Err(Error::Timeout),
    Err(mpsc::RecvTimeoutError::Disconnected)=>Err(Error::DeliveryUnknown),
   };
  }
 }
}
impl Drop for Pending{fn drop(&mut self){if self.alive.load(Ordering::Acquire)&&self.alive.swap(false,Ordering::AcqRel){self.remove();}}}
#[derive(Clone)]
struct ReceiveCredit{_custody:Arc<CreditCustody>}
struct CreditCustody{shared:Weak<Shared>,peer:NodeName,session:u64,bytes:u64,response:bool}
impl Drop for CreditCustody{
 fn drop(&mut self){
  let measured=crate::perf::Marker::new();let Some(shared)=self.shared.upgrade() else{return};let Some(peer)=shared.peers.get(&self.peer) else{return};
  let (failed,notify)={let mut state=lock(&peer.state);if state.lease.connection_id()!=self.session||state.health.down.is_some(){return;}let credit=if self.response{&mut state.responses}else{&mut state.credit};let was_pending=credit.needs_announce();let failed=credit.release_rx(self.bytes).is_err();(failed,!was_pending&&credit.needs_announce())};
  if notify{peer.changed.notify_all();}
if failed{health::close_peer(&shared,&self.peer,self.session,DownReason::ProtocolError);}measured.record(crate::perf::Stage::CreditRelease);
 }
}
#[derive(Clone,Debug)]
pub enum IncomingKind{Call,Spawn{entry:String,release:[u8;32],initializer:Option<u32>},Stop,Release{scope:String,command:crate::release::Command}}
pub struct SpawnCall{pub entry:String,pub release:[u8;32],pub actor:u128,pub version:u32,pub directory:[u8;32],pub initializer:Option<(u32,Vec<u8>)>}
pub struct Incoming{pub operation:IncomingKind,pub peer:NodeName,pub connection_id:u64,pub reference:Reference,pub binding:Binding,pub handler:u32,pub payload:Vec<u8>,pub deadline:Instant,shared:Arc<Shared>,session_live:Arc<AtomicBool>,packet:Packet,_bytes:Bytes,_credit:ReceiveCredit,queued_at:crate::perf::Marker}
impl Incoming{
 pub fn trace(&self)->Option<&crate::trace::RequestContext>{self.packet.trace.as_ref()}
 /// Recheck after business-queue handoff; an export may have changed schema
 /// since this packet was admitted by the receive thread.
 pub fn export_current(&self)->bool{
  read_lock(&self.shared.exports).get_by_addr(&self.binding.address).is_some_and(|export|export.binding==self.binding)
 }
 /// A replacement can only be installed after this exact lease has closed.
 pub fn session_open(&self)->bool{
  !self.shared.closed.load(Ordering::Acquire)&&self.session_live.load(Ordering::Acquire)
   &&self.connection_id==self._credit._custody.session&&self.peer==self._credit._custody.peer
 }
 #[expect(clippy::result_large_err)] // Return incoming custody on rejection without boxing the retry path.
 pub fn spawned(self,address:RemoteActor)->Result<WriteReceipt,(Error,Self)>{
  if !matches!(self.operation,IncomingKind::Spawn{..})||address.owner!=self.shared.local.id||address.owner_epoch!=self.shared.local.incarnation||address.slot==0{return Err((Error::Protocol,self));}
  self.control_reply(Kind::Spawned,address,vec![])
 }
 #[expect(clippy::result_large_err)] // Return incoming custody on rejection without boxing the retry path.
 pub fn stopped(self,stopped:bool)->Result<WriteReceipt,(Error,Self)>{if !matches!(self.operation,IncomingKind::Stop){return Err((Error::Protocol,self));}let route=self.packet.route;self.control_reply(Kind::Stopped,route,vec![u8::from(stopped)])}
 #[expect(clippy::result_large_err)] // Return incoming custody on queue pressure for retry.
 pub fn reject(self,reason:&str)->Result<WriteReceipt,(Error,Self)>{
  if reason.len()>wire::MAX_REJECTION{return Err((Error::Limit,self));}let route=self.packet.route;self.control_reply(Kind::Error,route,reason.as_bytes().to_vec())
 }
 #[expect(clippy::result_large_err)] // Return incoming custody on queue pressure for retry.
 fn control_reply(self,kind:Kind,route:RemoteActor,body:Vec<u8>)->Result<WriteReceipt,(Error,Self)>{
  let mut packet=self.packet.header();packet.kind=kind;packet.ttl=0;packet.route=route;packet.body=body;let(sender,receiver)=completion::channel();
  match enqueue_credited(&self.shared,&self.peer,self.connection_id,&packet,None,Some(sender),Some(self._credit.clone())){Ok(())=>Ok(WriteReceipt{receiver}),Err(error)=>Err((error,self))}
 }
 /// Retry this encoded reply on queue pressure, never the executed Handler.
 #[expect(clippy::result_large_err)] // Return both custody and the existing payload allocation for retry.
 pub fn reply(self,payload:Vec<u8>)->Result<WriteReceipt,(Error,Self,Vec<u8>)>{
  if payload.len()>MAX_BODY{return Err((Error::Limit,self,payload));}
  let mut packet=self.packet.header();packet.kind=Kind::Reply;packet.ttl=0;packet.body=payload;
  let (sender,receiver)=completion::channel();
  match enqueue_reusing(&self.shared,&self.peer,self.connection_id,&mut packet,Some(sender),self._credit.clone()){
   Ok(())=>Ok(WriteReceipt{receiver}),Err(error)=>Err((error,self,packet.body)),
  }
 }
}
pub struct WriteReceipt{receiver:completion::Receiver<Result<(),Error>>}
impl WriteReceipt{pub fn wait(mut self,timeout:Duration)->Result<(),Error>{self.receiver.recv_timeout(timeout).map_err(|_|Error::DeliveryUnknown)?}}
struct EndpointCore{handle:Handle,threads:Vec<JoinHandle<()>>}
impl EndpointCore{
 fn shutdown(&mut self){self.handle.close();for thread in self.threads.drain(..){if thread.thread().id()!=thread::current().id(){let _=thread.join();}}}
}
impl Drop for EndpointCore{fn drop(&mut self){self.shutdown();}}
pub struct Endpoint{core:EndpointCore,incoming:ReceiveShard}
/// Single consumer for a stable subset of peers. Connections retain their
/// shard across reconnect; independent shards can be served concurrently.
pub struct ReceiveShard{handle:Handle,incoming:inbox::Receiver<Incoming>}
/// Lifetime owner for an endpoint with independently driven receivers.
pub struct ShardedEndpoint(EndpointCore);
impl ShardedEndpoint{
 pub fn handle(&self)->Handle{self.0.handle.clone()}
 pub fn shutdown(&mut self){self.0.shutdown();}
}
impl Endpoint{
 pub fn start(local:NodeIdentity,leases:Vec<PeerLease>)->Result<Self,Error>{Self::start_exported(local,leases,vec![])}
 pub fn start_exported(local:NodeIdentity,leases:Vec<PeerLease>,exports:Vec<ExportSpec>)->Result<Self,Error>{Self::start_configured(local,leases,exports,LivenessConfig::default())}
 pub fn start_configured(local:NodeIdentity,leases:Vec<PeerLease>,exports:Vec<ExportSpec>,liveness:LivenessConfig)->Result<Self,Error>{
  Self::start_flow(local,leases,exports,liveness,CreditConfig::default(),BatchConfig::default())
 }
 pub fn start_flow(local:NodeIdentity,leases:Vec<PeerLease>,exports:Vec<ExportSpec>,liveness:LivenessConfig,credit:CreditConfig,batch:BatchConfig)->Result<Self,Error>{
  if leases.is_empty(){return Err(Error::Limit);}
  Self::start_single_inbox(local,leases,exports,liveness,credit,batch)
 }
 /// Split ingress along the existing reactor assignments. Each shard
 /// preserves FIFO per peer, with the original endpoint-wide byte budget.
 pub fn start_flow_sharded(local:NodeIdentity,leases:Vec<PeerLease>,exports:Vec<ExportSpec>,liveness:LivenessConfig,credit:CreditConfig,batch:BatchConfig)->Result<(ShardedEndpoint,Vec<ReceiveShard>),Error>{
  if leases.is_empty(){return Err(Error::Limit);}
  let (core,receivers)=Self::start_endpoint(local,leases,exports,liveness,credit,batch,true)?;
  Ok((ShardedEndpoint(core),receivers))
 }
 pub(crate) fn start_idle(local:NodeIdentity,liveness:LivenessConfig,credit:CreditConfig,batch:BatchConfig)->Result<Self,Error>{
  Self::start_single_inbox(local,Vec::new(),Vec::new(),liveness,credit,batch)
 }
 fn start_single_inbox(local:NodeIdentity,leases:Vec<PeerLease>,exports:Vec<ExportSpec>,liveness:LivenessConfig,credit:CreditConfig,batch:BatchConfig)->Result<Self,Error>{
  let (core,mut receivers)=Self::start_endpoint(local,leases,exports,liveness,credit,batch,false)?;
  Ok(Self{core,incoming:receivers.pop().expect("single inbox")})
 }
 fn start_endpoint(local:NodeIdentity,leases:Vec<PeerLease>,exports:Vec<ExportSpec>,liveness:LivenessConfig,credit:CreditConfig,batch:BatchConfig,sharded:bool)->Result<(EndpointCore,Vec<ReceiveShard>),Error>{
  liveness.validate().and_then(|_|credit.validate()).and_then(|_|batch.validate()).map_err(|_|Error::Limit)?;
  local.validate().map_err(|_|Error::Protocol)?;
  // Stable peer shards preserve per-connection order; share the original
  // endpoint-wide buffer budgets instead of multiplying memory by shard count.
  let max_owners=cel_memory::topology::scheduler_count().max(1);
  let owners=leases.len().div_ceil(2).max(1).min(max_owners);
  let first=crate::transport::reactor::Reactor::new().map_err(|_|Error::Thread)?;
  let first_handle=first.handle();let mut reactors=vec![first];
  for _ in 1..owners{reactors.push(crate::transport::reactor::Reactor::new_shared(&first_handle).map_err(|_|Error::Thread)?);}
  let reactor_handles=reactors.iter().map(|reactor|reactor.handle()).collect::<Vec<_>>();
  let shard_count=if sharded{owners}else{1};
  let (incoming,receivers):(Vec<_>,Vec<_>)=(0..shard_count).map(|index|{
   let peers=leases.len()/shard_count+usize::from(index<leases.len()%shard_count);
   inbox::channel(incoming_capacity(&credit,peers))
  }).unzip();
  let writer_wakes:Vec<Arc<WriterShardWake>>=(0..owners).map(|_|Arc::new(WriterShardWake::new())).collect();
  let mut writer_groups:Vec<Vec<(NodeName,Receiver<health::Control>)>>=(0..owners).map(|_|Vec::new()).collect();
  let mut peers=BTreeMap::new();let mut journal=EventLog{queue:VecDeque::new(),dropped:0};
  for (index,lease) in leases.into_iter().enumerate(){
   validate_lease(&local,&liveness,&lease)?;let name=lease.info().peer.name.clone();if peers.contains_key(&name){return Err(Error::Protocol);}
   lease.enable_actor_stream().map_err(|_|Error::Protocol)?;
   let reactor=index%owners;lease.adopt_reactor(&reactor_handles[reactor]).map_err(|_|Error::Protocol)?;
   journal.push(up_event(&lease));let (controls,control_reader)=mpsc::sync_channel(8);
   let ingress=if sharded{reactor}else{0};
   peers.insert(name.clone(),Peer{state:Mutex::new(PeerState{lease:Arc::new(lease),health:health::Health::new(liveness.interval),credit:credit::Credit::new(&credit),responses:credit::Credit::new(&credit),down_published:false,attempts:0,reconnects:0,retry_at:None,retry_error:None,batch_until:None,writer_parked:false,initial_credit_sent:false,write_queue:VecDeque::with_capacity(64)}),changed:WriterWake(Arc::clone(&writer_wakes[reactor])),controls,queued:Arc::new(AtomicUsize::new(0)),writes:Arc::new(AtomicUsize::new(0)),active:Arc::new(AtomicUsize::new(0)),reactor,ingress});
   writer_groups[reactor].push((name,control_reader));
  }
  let eligible=peers.len()==1;
  let drivers=reactors.into_iter().map(|reactor|Arc::new(driver::Driver::new(reactor,eligible))).collect::<Vec<_>>();
  let byte_budget=usize::try_from(credit.bytes).unwrap_or(usize::MAX).saturating_mul(peers.len().max(1)).max(BYTE_BUDGET);
  let peers=PeerDirectory::from_btree(peers);
  let shared=Arc::new(Shared{local,peers,waiting:WaitingTable::new(),exports:ExportStore::default(),incoming,closed:AtomicBool::new(false),liveness,credit,batch,events:Mutex::new(journal),completion_waker:Mutex::new(None),
   request_bytes:Arc::new(AtomicUsize::new(0)),write_bytes:Arc::new(AtomicUsize::new(0)),incoming_bytes:Arc::new(AtomicUsize::new(0)),byte_budget,monitors:Mutex::new(monitor::Book::default()),monitor_entries:AtomicUsize::new(0),groups:Mutex::new(groups::Book::default()),pg:pg::Source::default(),reactors:reactor_handles,drivers,direct:AtomicU64::new(0),queued:AtomicU64::new(0),release_peers:Mutex::new(BTreeSet::new())});
  let mut endpoint=EndpointCore{handle:Handle{shared:Arc::clone(&shared),wake:None},threads:vec![]};
  for export in exports{endpoint.handle.publish(&export.name,export.actor_type,export.version,export.directory,export.handlers)?;}
  for (index,driver) in shared.drivers.iter().enumerate(){
   let state=Arc::clone(&shared);let driver=Arc::clone(driver);
   endpoint.threads.push(thread::Builder::new().name(format!("cel-node-reactor-{index}")).stack_size(cel_memory::topology::AUX_THREAD_STACK_BYTES).spawn(move||driver.run(state)).map_err(|_|Error::Thread)?);
  }
  for (index,group) in writer_groups.into_iter().enumerate(){
   if group.is_empty(){continue;}
   let state=Arc::clone(&shared);let wake=Arc::clone(&writer_wakes[index]);
   endpoint.threads.push(thread::Builder::new().name(format!("cel-rpc-write-{index}")).stack_size(cel_memory::topology::AUX_THREAD_STACK_BYTES).spawn(move||io::writer_shard_loop(state,group,wake)).map_err(|_|Error::Thread)?);
  }
  let receivers=receivers.into_iter().map(|incoming|ReceiveShard{handle:endpoint.handle.clone(),incoming}).collect();
  Ok((endpoint,receivers))
 }
 pub fn handle(&self)->Handle{self.core.handle.clone()}
 pub fn try_receive(&self)->Result<Option<Incoming>,Error>{self.incoming.try_receive()}
 pub fn receive_timeout(&self,timeout:Duration)->Result<Option<Incoming>,Error>{self.incoming.receive_timeout(timeout)}
 /// Replace the buffer with up to `limit` ready requests, waiting for the first only.
 pub fn receive_batch_timeout(&self,timeout:Duration,output:&mut Vec<Incoming>,limit:usize)->Result<usize,Error>{
  self.incoming.receive_batch_timeout(timeout,output,limit)
 }
 pub fn shutdown(&mut self){self.core.shutdown();}
}
impl ReceiveShard{
 fn accept_incoming(&self,value:&Incoming)->bool{
  if !value.session_open(){return false;}
  value.queued_at.record(crate::perf::Stage::BusinessQueue);true
 }
 pub fn try_receive(&self)->Result<Option<Incoming>,Error>{loop{match self.incoming.try_recv(){Ok(value) if self.accept_incoming(&value)=>return Ok(Some(value)),Ok(_)=>continue,Err(TryRecvError::Empty)=>return Ok(None),Err(_)=>return Err(Error::Closed)}}}
 pub fn receive_timeout(&self,timeout:Duration)->Result<Option<Incoming>,Error>{
  if timeout>Duration::from_secs(60){return Err(Error::Limit);}let deadline=Instant::now()+timeout;
  let shared=&self.handle.shared;
  if shared.drivers[0].eligible&&!timeout.is_zero(){
   loop {
    if let Some(value)=self.try_receive()?{return Ok(Some(value));}
    if self.handle.is_closed(){return Err(Error::Closed);}
    if !shared.drivers[0].serial(shared){shared.drivers[0].yield_background();break;}
    let remaining=deadline.saturating_duration_since(Instant::now());if remaining.is_zero(){return Ok(None);}
    shared.drivers[0].receive(shared,remaining)?;
   }
  }
  loop{match self.incoming.recv_deadline(deadline){Ok(value) if self.accept_incoming(&value)=>return Ok(Some(value)),Ok(_)=>continue,Err(mpsc::RecvTimeoutError::Timeout)=>return Ok(None),Err(_)=>return Err(Error::Closed)}}
 }
 /// Replace the buffer with up to `limit` ready requests in FIFO order.
 /// Waits for the first request only. Each returned request still owns its
 /// receive credit until it is replied to or dropped.
 /// Cooperative single-peer endpoints return one request at a time.
 pub fn receive_batch_timeout(&self,timeout:Duration,output:&mut Vec<Incoming>,limit:usize)->Result<usize,Error>{
  if limit==0||limit>CAPACITY||timeout>Duration::from_secs(60){return Err(Error::Limit);}
  output.clear();
  // Keep cooperative socket polling on the single-peer path.
  if limit==1||self.handle.shared.drivers[0].eligible{
   if let Some(value)=self.receive_timeout(timeout)?{output.push(value);}
   return Ok(output.len());
  }
  let deadline=Instant::now()+timeout;
  output.reserve(limit);
  loop{
   match self.incoming.recv_batch_deadline(deadline,output,limit){
    Ok(())=>{
     // Stale entries release credit here, outside the inbox lock.
     output.retain(|value|self.accept_incoming(value));
     if !output.is_empty(){return Ok(output.len());}
    },
    Err(mpsc::RecvTimeoutError::Timeout)=>return Ok(0),
    Err(mpsc::RecvTimeoutError::Disconnected)=>return Err(Error::Closed),
   }
  }
 }
}
impl Handle{
 pub fn observer(&self)->Observer{Observer{shared:Arc::downgrade(&self.shared),local:self.shared.local.clone()}}
 pub fn local(&self)->&NodeIdentity{&self.shared.local}
 pub fn handoff_stats(&self)->HandoffStats{HandoffStats{direct_submissions:self.shared.direct.load(Ordering::Relaxed),queued_submissions:self.shared.queued.load(Ordering::Relaxed),idle_socket_completions:self.reactor_stats().idle_completions}}
 pub fn set_completion_waker(&self,wake:Option<CompletionWaker>){*lock(&self.shared.completion_waker)=wake;}
 /// Bind wake custody to this VM handle instead of replacing another VM's
 /// callback on a shared node. Pending work captures this exact callback.
 pub fn with_completion_waker(&self,wake:CompletionWaker)->Self{Self{shared:Arc::clone(&self.shared),wake:Some(wake)}}
 fn callback(&self)->Option<CompletionWaker>{self.wake.clone().or_else(||lock(&self.shared.completion_waker).clone())}
 pub fn unbound_exports(&self)->Vec<Binding>{read_lock(&self.shared.exports).values().filter(|export|export.owner.is_none()).map(|export|export.binding.clone()).collect()}
 pub fn bind_export_context(&self,address:RemoteActor,owner:u64)->Result<(),Error>{
  if owner==0{return Err(Error::Protocol);}
  let mut exports=write_lock(&self.shared.exports);let export=exports.get_by_addr_mut(&address).ok_or(Error::UnknownExport)?;
  if export.owner.is_some_and(|old|old!=owner){return Err(Error::Full);}
  export.owner=Some(owner);export.wake=self.callback();let wake=export.wake.clone();drop(exports);
  monitor::bind_waker(&self.shared,address,wake);Ok(())
 }
 pub fn peer_info(&self,name:&NodeName)->Option<PeerInfo>{self.shared.peers.get(name).map(health::snapshot)}
 pub fn peer_states(&self)->Vec<PeerInfo>{self.shared.peers.values().map(health::snapshot).collect()}
 pub fn events(&self)->Vec<NodeEvent>{lock(&self.shared.events).queue.iter().cloned().collect()}
 pub(crate) fn record_connection_failure(&self,event:NodeEvent){if matches!(event,NodeEvent::ConnectionFailed{..}){lock(&self.shared.events).push(event);}}
 pub fn take_events(&self)->EventBatch{let mut log=lock(&self.shared.events);EventBatch{events:log.queue.drain(..).collect(),dropped:std::mem::take(&mut log.dropped)}}
 pub fn is_closed(&self)->bool{self.shared.closed.load(Ordering::Acquire)}
 pub fn reactor_count(&self)->usize{self.shared.reactors.len()}
 pub fn incoming_slots(&self)->usize{incoming_capacity(&self.shared.credit,self.shared.peers.len())}
 pub fn reactor_stats(&self)->ReactorStats{
  let mut sum=self.shared.reactors[0].stats();
  for handle in &self.shared.reactors[1..]{
   let stats=handle.stats();sum.active+=stats.active;sum.polls+=stats.polls;sum.read_calls+=stats.read_calls;sum.write_calls+=stats.write_calls;sum.idle_completions+=stats.idle_completions;
  }sum
 }
 pub fn replace_lease(&self,lease:PeerLease)->Result<(),Error>{
  validate_lease(&self.shared.local,&self.shared.liveness,&lease)?;let name=lease.info().peer.name.clone();
  let peer=self.shared.peers.get(&name).ok_or(Error::PeerMissing)?;lease.enable_actor_stream().map_err(|_|Error::Protocol)?;
  let mut state=lock(&peer.state);
  if self.is_closed(){return Err(Error::Closed);}
  if state.health.down.is_none()||!state.down_published||lease.connection_id()==state.lease.connection_id(){return Err(Error::Full);}
  lease.adopt_reactor(&self.shared.reactors[peer.reactor]).map_err(|_|Error::Protocol)?;
  let event=up_event(&lease);state.lease=Arc::new(lease);state.health=health::Health::new(self.shared.liveness.interval);state.credit=credit::Credit::new(&self.shared.credit);state.responses=credit::Credit::new(&self.shared.credit);state.down_published=false;
  state.reconnects=state.reconnects.saturating_add(1);state.retry_at=None;state.retry_error=None;state.batch_until=None;state.initial_credit_sent=false;
  lock(&self.shared.events).push(event);peer.changed.notify_all();Ok(())
 }
 pub fn disconnect_peer(&self,name:&NodeName)->bool{
  let Some(peer)=self.shared.peers.get(name) else{return false;};
  let session={
   let state=lock(&peer.state);
   if state.health.down.is_some()||!state.lease.is_open(){return false;}
   state.lease.connection_id()
  };
  health::close_peer(&self.shared,name,session,DownReason::ExplicitDisconnect);
  true
 }
 pub fn note_retry(&self,name:&NodeName,at:Option<Instant>,error:Option<&'static str>,attempted:bool){
  if let Some(peer)=self.shared.peers.get(name){let mut state=lock(&peer.state);state.retry_at=at;state.retry_error=error;if attempted{state.attempts=state.attempts.saturating_add(1);}}
 }
 pub fn nodes(&self)->Vec<NodeName>{self.shared.peers.iter().filter_map(|(name,peer)|{let state=lock(&peer.state);(state.health.down.is_none()&&state.lease.is_open()).then(||name.clone())}).collect()}
 pub fn visible_nodes(&self)->Vec<NodeName>{self.shared.peers.iter().filter_map(|(name,peer)|{
  let state=lock(&peer.state);
  (state.health.down.is_none()&&state.lease.is_open()&&state.lease.info().visibility==crate::node::NodeVisibility::Visible).then(||name.clone())
 }).collect()}
 pub fn binding_live(&self,binding:&Binding)->bool{self.shared.peers.get(&binding.peer).is_some_and(|peer|{let state=lock(&peer.state);state.health.down.is_none()&&state.lease.is_open()&&state.lease.connection_id()==binding.connection_id&&binding.address.owner==state.lease.info().peer.id&&binding.address.owner_epoch==state.lease.info().peer.incarnation})}
 pub fn publish(&self,name:&str,actor:u128,version:u32,directory:[u8;32],handlers:BTreeSet<u32>)->Result<RemoteActor,Error>{
  static NEXT:AtomicU64=AtomicU64::new(1);
  if !valid_name(name)||actor==0||actor==wire::CONTROL_TYPE||version==0||handlers.is_empty()||handlers.contains(&0){return Err(Error::Protocol);}
  let mut exports=write_lock(&self.shared.exports);if self.is_closed(){return Err(Error::Closed);}
if exports.contains_key(name){return Err(Error::Full);}
  let slot=NEXT.try_update(Ordering::Relaxed,Ordering::Relaxed,|v|v.checked_add(1)).map_err(|_|Error::Limit)?;
  let address=RemoteActor{slot,generation:1,owner:self.shared.local.id,owner_epoch:self.shared.local.incarnation};
  exports.insert(name.into(),Export{binding:Binding{peer:self.shared.local.name.clone(),connection_id:0,address,actor_type:actor,version,directory},handlers,owner:None,wake:None});Ok(address)
 }
 pub fn unpublish(&self,name:&str){self.unpublish_with_reason(name,RemoteExit::Unpublished);}
 pub fn lookup(&self,peer:&NodeName,name:&str,actor:u128,version:u32,directory:[u8;32],timeout:Duration)->Result<Pending,Error>{
  let target=self.shared.peers.get(peer).ok_or(Error::PeerMissing)?;let lease=Arc::clone(&lock(&target.state).lease);
  let reference=Reference::fresh().map_err(|_|Error::Limit)?;
  self.submit(peer,lease.connection_id(),Packet{kind:Kind::Lookup,reference,actor,version,directory,handler:0,ttl:milliseconds(timeout)?,route:control(&lease.info().peer),name:name.into(),body:vec![],trace:None},timeout)
 }
 pub fn request(&self,binding:&Binding,reference:Reference,handler:u32,payload:Vec<u8>,timeout:Duration)->Result<Pending,Error>{
  self.request_with_reply_limit(binding,reference,handler,payload,timeout,MAX_BODY)
 }
 /// Reserve space for a bounded reply. An oversized reply fails this request
 /// with `Error::Limit` before it can enter the completion buffer.
 pub fn request_with_reply_limit(&self,binding:&Binding,reference:Reference,handler:u32,payload:Vec<u8>,timeout:Duration,reply_limit:usize)->Result<Pending,Error>{
  self.submit_with_reply_limit(&binding.peer,binding.connection_id,Packet{kind:Kind::Call,reference,actor:binding.actor_type,version:binding.version,directory:binding.directory,handler,ttl:milliseconds(timeout)?,route:binding.address,name:String::new(),body:payload,trace:None},timeout,reply_limit)
 }
 pub fn request_with_trace(&self,binding:&Binding,reference:Reference,handler:u32,payload:Vec<u8>,timeout:Duration,trace:crate::trace::RequestContext)->Result<Pending,Error>{
  self.submit_with_reply_limit(&binding.peer,binding.connection_id,Packet{kind:Kind::Call,reference,actor:binding.actor_type,version:binding.version,directory:binding.directory,handler,ttl:milliseconds(timeout)?,route:binding.address,name:String::new(),body:payload,trace:Some(trace)},timeout,MAX_BODY)
 }
 pub fn spawn_remote(&self,peer:&NodeName,call:SpawnCall,timeout:Duration)->Result<Pending,Error>{
  let target=self.shared.peers.get(peer).ok_or(Error::PeerMissing)?;let lease=Arc::clone(&lock(&target.state).lease);
  let mut body=call.release.to_vec();let handler=if let Some((id,args))=call.initializer{body.extend_from_slice(&args);id}else{0};
  self.submit(peer,lease.connection_id(),Packet{kind:Kind::Spawn,reference:Reference::fresh().map_err(|_|Error::Limit)?,actor:call.actor,version:call.version,directory:call.directory,handler,ttl:milliseconds(timeout)?,route:control(&lease.info().peer),name:call.entry,body,trace:None},timeout)
 }
 pub fn stop_remote(&self,binding:&Binding,timeout:Duration)->Result<Pending,Error>{
  self.submit(&binding.peer,binding.connection_id,Packet{kind:Kind::Stop,reference:Reference::fresh().map_err(|_|Error::Limit)?,actor:binding.actor_type,version:binding.version,directory:binding.directory,handler:0,ttl:milliseconds(timeout)?,route:binding.address,name:String::new(),body:vec![],trace:None},timeout)
 }
 fn submit(&self,peer:&NodeName,session:u64,packet:Packet,timeout:Duration)->Result<Pending,Error>{
  self.submit_with_reply_limit(peer,session,packet,timeout,MAX_BODY)
 }
 fn submit_with_reply_limit(&self,peer:&NodeName,session:u64,mut packet:Packet,timeout:Duration,reply_limit:usize)->Result<Pending,Error>{
  let began=crate::perf::Marker::new();
  if self.is_closed(){return Err(Error::Closed);}wire::valid(&packet)?;
  if reply_limit>MAX_BODY{return Err(Error::Limit);}
  let reserved=if matches!(packet.kind,Kind::Call|Kind::CallContinuation){
   let target=if reply_limit==MAX_BODY{packet.body.len().clamp(DEFAULT_CALL_RESERVE,MAX_BODY)}else{reply_limit};
   target.max(wire::MAX_REJECTION)
  }else if packet.kind==Kind::GroupQuery{64*1024}else{512};
  let bytes=Bytes::reserve(&self.shared.request_bytes,reserved,self.shared.byte_budget)?;
  let reference=packet.reference;let at=Instant::now()+timeout;let(sender,receiver)=completion::channel();let alive=receiver.cell();let wake=self.callback();
  let missing_peer = if matches!(packet.kind, Kind::Call | Kind::CallContinuation | Kind::Stop) {
   Error::StaleBinding
  } else {
   Error::PeerMissing
  };
  let target = self.shared.peers.get(peer).ok_or(missing_peer)?;
  let active = Arc::clone(&target.active);
  let mut metadata=packet.header();if packet.kind==Kind::Release{metadata.body=packet.body.clone();}
   active.fetch_add(1,Ordering::AcqRel);
   self.shared.waiting.insert(reference,Waiting{peer:peer.clone(),session,packet:metadata,at,alive:Arc::clone(&alive),sender,bytes,reply_limit,wake,active:QueueSlot{used:active}})?;
  let measured = crate::perf::Marker::new();
  let mut payload = wire::encode_reusing_validated(&mut packet);
  measured.record(crate::perf::Stage::RequestEncode);
  let context = WriteContext { alive: Some(Arc::clone(&alive)), ack: None, credit: None };
  if let Err(error) = enqueue_payload(&self.shared, peer, session, &packet, &mut payload, context) {
   let _=self.shared.waiting.remove_if(reference,|entry|Arc::ptr_eq(&entry.alive,&alive));return Err(error);
  }
  began.record(crate::perf::Stage::RequestSubmit);
  Ok(Pending{shared:Arc::clone(&self.shared),reference,receiver,at,alive,reactor:target.reactor})
 }
 pub fn close(&self){
  if self.shared.closed.swap(true,Ordering::AcqRel){return;}write_lock(&self.shared.exports).clear();
  for inbox in &self.shared.incoming{inbox.close();}
  for reactor in &self.shared.reactors{reactor.wake();}
  for(name,peer) in &self.shared.peers{let id=lock(&peer.state).lease.connection_id();health::close_peer(&self.shared,name,id,DownReason::Shutdown);peer.changed.notify_all();}
 }
}
fn validate_lease(local:&NodeIdentity,liveness:&LivenessConfig,lease:&PeerLease)->Result<(),Error>{
 if lease.info().local!=*local||!lease.is_open()||lease.read_timeout()<liveness.timeout+liveness.interval||lease.send_frame_limit()<crate::HEADER+160{return Err(Error::Protocol);}Ok(())
}
fn up_event(lease:&PeerLease)->NodeEvent{NodeEvent::NodeUp{peer:lease.info().peer.clone(),visibility:lease.info().visibility,connection_id:lease.connection_id()}}
fn milliseconds(timeout:Duration)->Result<u32,Error>{let n=timeout.as_millis();if n==0||n>60_000{Err(Error::Limit)}else{Ok(n as u32)}}
fn control(identity:&NodeIdentity)->RemoteActor{RemoteActor{slot:0,generation:1,owner:identity.id,owner_epoch:identity.incarnation}}
fn enqueue_credited(shared:&Arc<Shared>,name:&NodeName,session:u64,packet:&Packet,alive:Option<Arc<completion::Cell<Completion>>>,ack:Option<completion::Sender<Result<(),Error>>>,credit:Option<ReceiveCredit>)->Result<(),Error>{
 let measured=crate::perf::Marker::new();let mut payload=wire::encode(packet)?;measured.record(crate::perf::Stage::RequestEncode);
 enqueue_payload(shared,name,session,packet,&mut payload,WriteContext{alive,ack,credit})
}
fn enqueue_reusing(shared:&Arc<Shared>,name:&NodeName,session:u64,packet:&mut Packet,ack:Option<completion::Sender<Result<(),Error>>>,credit:ReceiveCredit)->Result<(),Error>{
 let body=packet.body.len();let measured=crate::perf::Marker::new();let mut payload=wire::encode_reusing(packet)?;let header=payload.len()-body;measured.record(crate::perf::Stage::RequestEncode);
 let result=enqueue_payload(shared,name,session,packet,&mut payload,WriteContext{alive:None,ack,credit:Some(credit)});
 if result.is_err()&&packet.body.is_empty(){payload.copy_within(header..,0);payload.truncate(body);packet.body=payload;}
 result
}
struct WriteContext{alive:Option<Arc<completion::Cell<Completion>>>,ack:Option<completion::Sender<Result<(),Error>>>,credit:Option<ReceiveCredit>}
fn enqueue_payload(shared:&Arc<Shared>,name:&NodeName,session:u64,packet:&Packet,payload:&mut Vec<u8>,context:WriteContext)->Result<(),Error>{
 let WriteContext{alive,ack,credit}=context;
 let peer=shared.peers.get(name).ok_or(Error::PeerMissing)?;let bytes=Bytes::reserve(&shared.write_bytes,payload.len(),shared.byte_budget)?;
 // Local submissions cannot consume the reply reserve. Reply custody
 // remains held through the write, bounding response generation as well.
 let slot=if alive.is_some(){
  peer.queued.try_update(Ordering::AcqRel,Ordering::Acquire,|n|(n<CAPACITY).then_some(n+1)).map_err(|_|Error::Full)?;
  Some(QueueSlot{used:Arc::clone(&peer.queued)})
 }else{None};
 peer.writes.try_update(Ordering::AcqRel,Ordering::Acquire,|n|(n<CAPACITY+64).then_some(n+1)).map_err(|_|Error::Full)?;
 let order=QueueSlot{used:Arc::clone(&peer.writes)};
 let mut state=lock(&peer.state);
 // Validate the exact remote binding at the same fence that reserves its
 // write, rather than taking peer.state once before submit and again here.
 if matches!(packet.kind,Kind::Call|Kind::CallContinuation|Kind::Stop)&&(state.health.down.is_some()||!state.lease.is_open()||state.lease.connection_id()!=session||packet.route.owner!=state.lease.info().peer.id||packet.route.owner_epoch!=state.lease.info().peer.incarnation){return Err(Error::StaleBinding);}
 if shared.closed.load(Ordering::Acquire)||state.health.down.is_some()||!state.lease.is_open(){return Err(Error::Closed);}
if state.lease.connection_id()!=session{return Err(Error::StaleBinding);}
 if payload.len()>state.lease.send_frame_limit(){return Err(Error::Limit);}
 let destination=if matches!(packet.kind,Kind::Lookup|Kind::Call|Kind::CallContinuation|Kind::Spawn|Kind::Stop|Kind::GroupJoin|Kind::GroupLeave|Kind::GroupQuery|Kind::Release){packet.route}else{control(&state.lease.info().peer)};
 let message=Message{origin:shared.local.id,destination,type_id:packet.actor,wire_version:packet.version,request_id:u128::from(packet.reference.parts()[2]),flags:0,payload:std::mem::take(payload)};
 let reference=alive.as_ref().map(|_|packet.reference);
 let job=Write{session,reference,message,alive,ack,_bytes:bytes,_slot:slot,_order:order,_credit:credit,queued_at:crate::perf::Marker::new()};
 let pipelined=peer.active.load(Ordering::Acquire)>1||state.credit.in_flight().frames>1||state.responses.in_flight().frames>1;
 if pipelined{state.batch_until=Some(Instant::now()+Duration::from_millis(2));}
 let batch_mode=state.batch_until.is_some_and(|until|Instant::now()<until);
 let job=if peer.writes.load(Ordering::Acquire)==1&&!batch_mode{match io::try_direct(shared,name,&mut state,job){Ok(done)=>{shared.direct.fetch_add(1,Ordering::Relaxed);drop(state);if let Some(done)=done{done.complete();}return Ok(());},Err(job)=>job}}else{job};
 state.write_queue.push_back(job);
 shared.queued.fetch_add(1,Ordering::Relaxed);
 // The producer checks this same queue under the peer lock before
 // parking. One notification covers all submissions before it wakes.
 let wake_writer=state.writer_parked;
 if wake_writer{state.writer_parked=false;}
 drop(state);
 if wake_writer{peer.changed.notify_one();}
 Ok(())
}
fn finish(waiting:Waiting,result:Result<Answer,Error>,credit:Option<CreditCustody>){
 // Retire the outstanding-call count before waking its caller; a serial
 // successor must not be mistaken for a concurrent pipeline.
 let Waiting{peer,packet,alive,active,sender,bytes,wake,..}=waiting;
 // Retire metadata before publication; retain the cancellation cell only long
 // enough to select a blocking waiter or the captured async notification.
 let blocking=alive.blocking();drop((peer,packet,active,alive));
 let measured=crate::perf::Marker::new();let published=sender.try_send(Completion{result,_bytes:bytes,_credit:credit,ready_at:crate::perf::Marker::new()}).is_ok();
 measured.record(crate::perf::Stage::CompletionPublish);let notify=published&&!blocking;
 if notify{if let Some(wake)=wake{crate::perf::Marker::new().record(crate::perf::Stage::CallerNotify);let _=std::panic::catch_unwind(std::panic::AssertUnwindSafe(||wake()));}}
}
fn fail_peer(shared:&Shared,name:&NodeName,session:u64,error:Error){
 let pending=shared.waiting.drain_matching(|v|&v.peer==name&&v.session==session);
 for waiting in pending{finish(waiting,Err(error),None);}
}
fn expire(shared:&Shared,name:&NodeName){
 let now=Instant::now();
 let expired=shared.waiting.drain_matching(|v|&v.peer==name&&now>=v.at);
 for waiting in expired{finish(waiting,Err(Error::Timeout),None);}
}
