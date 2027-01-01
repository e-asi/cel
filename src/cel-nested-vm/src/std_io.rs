//! Opt-in standard I/O driver for scheduled Owned async Actors. Files run on
//! a bounded blocking pool; TCP exchanges and persistent sockets share one
//! I/O owner thread with bounded Mio readiness turns.
//! No filesystem calls, DNS resolution, blocking socket I/O or sleeps run on
//! an Actor worker; controller-owned passive plain TCP streams may take a
//! non-blocking Packet4 fast path via `DirectTcp` and fall back to the Mio
//! owner on `WouldBlock`, active mode, TLS, or ownership handoff. All
//! completed replies retain their operation permit until admitted or fenced
//! out; registry backpressure never re-executes an operation.
mod active;
mod protocols;
pub(crate) use protocols::DirectWsSession;
pub(crate) use protocols::{DirectProtoSlot, ProtocolInlineOutcome};
use std::collections::{BTreeMap,HashMap,VecDeque};
use std::fs::OpenOptions;
use std::io::{self,Read,Seek,SeekFrom,Write};
use std::net::{SocketAddr,ToSocketAddrs};
use std::path::{Path,PathBuf,Component};
use std::sync::{Arc,Weak,Mutex,MutexGuard,RwLock,mpsc::{self,Sender,SyncSender,Receiver}};
use std::sync::atomic::{AtomicBool,AtomicU64,AtomicUsize,Ordering};
use std::thread::{self,JoinHandle};
use std::time::{Duration,Instant};
use cel_effects_executor::EffectExecutor;
use cel_net::exchange::WakeHandle;
use cel_net::sockets;
use celc_async_mir::builtins;
use celc_mir::sum_layout::{Value,ValueShape};
use crate::{Fault,scheduled_actor::{Effect,Reply,ScheduledActor},wait_registry::{Packet4Reply,WaitError}};

fn lock<T>(mutex:&Mutex<T>)->MutexGuard<'_,T>{mutex.lock().unwrap_or_else(|p|p.into_inner())}
fn invalid(message:impl Into<String>)->Fault{Fault::InvalidValue(message.into())}
fn input(message:&str)->io::Error{io::Error::new(io::ErrorKind::InvalidInput,message)}
pub(crate) const TRANSFER:&str="__cel_socket_transfer";
pub(crate) const ADOPT:&str="__cel_socket_adopt_scoped";
/// Configuration for file, DNS, exchange, and persistent socket effects.
#[derive(Clone,Debug)]
pub struct Config{
 /// Relative .cer file paths resolve below this existing directory.
 pub root:PathBuf,
 /// Environment snapshot exposed to programs. Embedders select the keys.
 pub environment:HashMap<String,String>,
 /// Whether this driver may acquire process standard input.
 pub stdin_enabled:bool,
 /// Number of threads for blocking file and DNS operations (0 = follow runtime worker count).
 pub file_workers:usize,
 /// Maximum single request payload or declared read length in bytes.
 pub max_bytes:usize,
 /// Maximum number of concurrent queued writes per socket behind an active write.
 pub max_queued_writes:usize,
 /// External commands permitted for `std::port::open` (empty = denied).
 pub allowed_ports:Vec<String>,
 /// Maximum concurrent external port processes.
 pub max_ports:usize,
}
impl Default for Config{
 fn default()->Self{Self{root:PathBuf::from("."),environment:HashMap::new(),stdin_enabled:false,file_workers:0,
  max_bytes:sockets::MAX_BYTES,
  max_queued_writes:sockets::DEFAULT_MAX_QUEUED_WRITES,
  allowed_ports:Vec::new(),
  max_ports:32}}
}
/// A point-in-time view of driver activity, capacity reservations and totals.
#[derive(Clone,Copy,Debug)]
pub struct Stats{
 /// Outstanding operation permits.
 pub inflight:usize,
 /// Outstanding business permits used by service drain accounting.
 pub business_inflight:usize,
 /// Total request bytes reserved by outstanding operations.
 pub request_bytes:usize,
 /// Operations admitted to the driver.
 pub submitted:u64,
 /// Replies published to their wait registries.
 pub delivered:u64,
 /// Replies retired without delivery.
 pub discarded:u64,
 /// Whether the driver has stopped accepting submissions.
 pub closed:bool,
 /// Number of persistent resources in the latest reactor snapshot.
 pub sockets:usize,
}
pub enum ObserverResource {
 Socket{ id:u64, owner:u64, socket:sockets::SocketInfo },
 Port{ id:u64, owner:Option<u64>, protocol:&'static str, parent:Option<u64> },
}
struct ObserverQuery {ports:bool, after:Option<u64>, limit:usize, reply:tokio::sync::oneshot::Sender<Option<Vec<ObserverResource>>>}
#[repr(align(64))]
struct ActorBudgetShard{counts:Mutex<HashMap<u64,usize,std::hash::BuildHasherDefault<FastU64Hasher>>>}
struct Budget{inflight:AtomicUsize,business:AtomicUsize,bytes:AtomicUsize,actors:Box<[ActorBudgetShard]>,shard_mask:usize}
impl Budget{
 fn new(workers:usize)->Self{
  let count=socket_shards_for_workers(workers);
  let actors=(0..count).map(|_|ActorBudgetShard{counts:Mutex::new(HashMap::default())}).collect::<Vec<_>>().into_boxed_slice();
  Self{inflight:AtomicUsize::new(0),business:AtomicUsize::new(0),bytes:AtomicUsize::new(0),actors,shard_mask:count-1}
 }
 #[inline]
 fn actor_shard(&self,actor:u64)->&ActorBudgetShard{
  let h=actor.wrapping_mul(0x9e37_79b9_7f4a_7c15);
  &self.actors[((h^(h>>32)) as usize)&self.shard_mask]
 }
 #[inline]
 fn reserve(&self,actor:u64,bytes:usize,business:bool){
  self.inflight.fetch_add(1,Ordering::Relaxed);
  if business{self.business.fetch_add(1,Ordering::Relaxed);}
  self.bytes.fetch_add(bytes,Ordering::Relaxed);
  *lock(&self.actor_shard(actor).counts).entry(actor).or_default()+=1;
 }
 #[inline]
 fn release(&self,actor:u64,bytes:usize,business:bool){
  self.inflight.fetch_sub(1,Ordering::Relaxed);
  if business{self.business.fetch_sub(1,Ordering::Relaxed);}
  self.bytes.fetch_sub(bytes,Ordering::Relaxed);
  let mut counts=lock(&self.actor_shard(actor).counts);
  if let Some(count)=counts.get_mut(&actor){*count-=1;if *count==0{counts.remove(&actor);}}
 }
 #[inline]
 fn has_actor(&self,actor:u64)->bool{
  lock(&self.actor_shard(actor).counts).contains_key(&actor)
 }
}
pub(super) fn socket_shards_for_workers(workers:usize)->usize{
 if workers<=1{1}else{cel_memory::topology::shards_for_workers(workers,4,16)}
}
#[derive(Default)]
struct FastU64Hasher(u64);
impl std::hash::Hasher for FastU64Hasher{
 #[inline] fn finish(&self)->u64{self.0}
 #[inline] fn write(&mut self,bytes:&[u8]){for &b in bytes{self.0=(self.0.rotate_left(5)^(b as u64)).wrapping_mul(0x517cc1b727220a95);}}
 #[inline] fn write_u64(&mut self,i:u64){self.0=(self.0.rotate_left(5)^i).wrapping_mul(0x517cc1b727220a95);}
}
const SOCKET_PAGE_SHIFT:usize=10;
const SOCKET_PAGE_SIZE:usize=1<<SOCKET_PAGE_SHIFT;
const SOCKET_PAGE_MASK:usize=SOCKET_PAGE_SIZE-1;
const SOCKET_PAGE_COUNT:usize=1024;
type SocketPage=Box<[arc_swap::ArcSwapOption<sockets::DirectTcp>;SOCKET_PAGE_SIZE]>;
type ListenerPage=Box<[arc_swap::ArcSwapOption<sockets::DirectListener>;SOCKET_PAGE_SIZE]>;
#[repr(align(64))]
struct DirectSocketShard{
 pages:Box<[std::sync::OnceLock<SocketPage>]>,
 overflow:RwLock<HashMap<u64,Arc<sockets::DirectTcp>,std::hash::BuildHasherDefault<FastU64Hasher>>>,
 listener_pages:Box<[std::sync::OnceLock<ListenerPage>]>,
 listener_overflow:RwLock<HashMap<u64,Arc<sockets::DirectListener>,std::hash::BuildHasherDefault<FastU64Hasher>>>,
}
impl DirectSocketShard{
 fn new()->Self{
  let pages=(0..SOCKET_PAGE_COUNT).map(|_|std::sync::OnceLock::new()).collect::<Vec<_>>().into_boxed_slice();
  let listener_pages=(0..SOCKET_PAGE_COUNT).map(|_|std::sync::OnceLock::new()).collect::<Vec<_>>().into_boxed_slice();
  Self{pages,overflow:RwLock::new(HashMap::default()),listener_pages,listener_overflow:RwLock::new(HashMap::default())}
 }
 fn alloc_page()->SocketPage{
  let mut v=Vec::with_capacity(SOCKET_PAGE_SIZE);
  for _ in 0..SOCKET_PAGE_SIZE{v.push(arc_swap::ArcSwapOption::empty());}
  v.into_boxed_slice().try_into().ok().expect("socket page length")
 }
 fn alloc_listener_page()->ListenerPage{
  let mut v=Vec::with_capacity(SOCKET_PAGE_SIZE);
  for _ in 0..SOCKET_PAGE_SIZE{v.push(arc_swap::ArcSwapOption::empty());}
  v.into_boxed_slice().try_into().ok().expect("listener page length")
 }
}
struct DirectSocketTable{
 shards:Box<[DirectSocketShard]>,
 listener_count:AtomicUsize,
}
impl DirectSocketTable{
 fn new(shard_count:usize)->Self{
  let count=shard_count.clamp(1,sockets::MAX_DIRECT_POLLER_SHARDS);
  let shards=(0..count).map(|_|DirectSocketShard::new()).collect::<Vec<_>>().into_boxed_slice();
  Self{shards,listener_count:AtomicUsize::new(0)}
 }
 fn insert_listener(&self,handle:u64,listener:Arc<sockets::DirectListener>){
  let Some(shard)=self.shards.get(sockets::handle_shard_index(handle)) else{return;};
  let slot=sockets::handle_local_slot(handle);
  let replaced=if slot<sockets::DIRECT_SLOT_OVERFLOW{
   let page=shard.listener_pages[slot>>SOCKET_PAGE_SHIFT].get_or_init(DirectSocketShard::alloc_listener_page);
   page[slot&SOCKET_PAGE_MASK].swap(Some(listener)).is_some()
  }else{
   shard.listener_overflow.write().unwrap_or_else(|p|p.into_inner()).insert(handle,listener).is_some()
  };
  if !replaced{self.listener_count.fetch_add(1,Ordering::Release);}
 }
 #[inline]
 fn get_listener(&self,handle:u64)->Option<Arc<sockets::DirectListener>>{
  if self.listener_count.load(Ordering::Acquire)==0{return None;}
  let shard=self.shards.get(sockets::handle_shard_index(handle))?;
  let slot=sockets::handle_local_slot(handle);
  if slot<sockets::DIRECT_SLOT_OVERFLOW{
   let page=shard.listener_pages[slot>>SOCKET_PAGE_SHIFT].get()?;
   let guard=page[slot&SOCKET_PAGE_MASK].load();
   let listener=guard.as_ref()?;
   if listener.handle()==handle{return Some(Arc::clone(listener));}
   return None;
  }
  shard.listener_overflow.read().unwrap_or_else(|p|p.into_inner()).get(&handle).cloned()
 }
 fn remove_listener(&self,handle:u64){
  if self.listener_count.load(Ordering::Acquire)==0{return;}
  let Some(shard)=self.shards.get(sockets::handle_shard_index(handle)) else{return;};
  let slot=sockets::handle_local_slot(handle);
  let mut removed=false;
  if slot<sockets::DIRECT_SLOT_OVERFLOW{
   if let Some(page)=shard.listener_pages[slot>>SOCKET_PAGE_SHIFT].get(){
    let cell=&page[slot&SOCKET_PAGE_MASK];
    loop{
     let cur=cell.load();
     let Some(listener)=cur.as_ref() else{break;};
     if listener.handle()!=handle{break;}
     let prev=cell.compare_and_swap(&cur,None);
     if prev.as_ref().is_some_and(|p|Arc::ptr_eq(p,listener)){
      removed=true;
      break;
     }
    }
   }
  }else{
   removed=shard.listener_overflow.write().unwrap_or_else(|p|p.into_inner()).remove(&handle).is_some();
  }
  if removed{self.listener_count.fetch_sub(1,Ordering::AcqRel);}
 }
 fn wake_all_listeners_for_shutdown(&self){
  if self.listener_count.load(Ordering::Acquire)==0{return;}
  for shard in self.shards.iter(){
   for cell in shard.listener_pages.iter(){
    if let Some(page)=cell.get(){
     for slot in page.iter(){
      let guard=slot.load();
      if let Some(listener)=guard.as_ref(){
       let _=listener.wake_direct_acceptor(false,false);
      }
     }
    }
   }
   let list:Vec<Arc<sockets::DirectListener>>=shard.listener_overflow.read().unwrap_or_else(|p|p.into_inner()).values().cloned().collect();
   for listener in list{
    let _=listener.wake_direct_acceptor(false,false);
   }
  }
 }
 fn take(&self,handle:u64)->Option<Arc<sockets::DirectTcp>>{
  let shard=self.shards.get(sockets::handle_shard_index(handle))?;
  let slot=sockets::handle_local_slot(handle);
  if slot<sockets::DIRECT_SLOT_OVERFLOW{
   let page=shard.pages[slot>>SOCKET_PAGE_SHIFT].get()?;
   let cell=&page[slot&SOCKET_PAGE_MASK];
   loop{
    let cur=cell.load();
    let direct=cur.as_ref()?;
    if direct.handle()!=handle{return None;}
    let prev=cell.compare_and_swap(&cur,None);
    if prev.as_ref().is_some_and(|p|Arc::ptr_eq(p,direct)){
     return Some(Arc::clone(direct));
    }
   }
  }
  shard.overflow.write().unwrap_or_else(|p|p.into_inner()).remove(&handle)
 }
 #[inline]
 fn get(&self,handle:u64)->Option<Arc<sockets::DirectTcp>>{
  let shard=self.shards.get(sockets::handle_shard_index(handle))?;
  let slot=sockets::handle_local_slot(handle);
  if slot<sockets::DIRECT_SLOT_OVERFLOW{
   let page=shard.pages[slot>>SOCKET_PAGE_SHIFT].get()?;
   let guard=page[slot&SOCKET_PAGE_MASK].load();
   let direct=guard.as_ref()?;
   if direct.handle()==handle{return Some(Arc::clone(direct));}
   return None;
  }
  shard.overflow.read().unwrap_or_else(|p|p.into_inner()).get(&handle).cloned()
 }
 #[inline]
 fn with_direct<R>(&self,handle:u64,f:impl FnOnce(&sockets::DirectTcp)->R)->Option<R>{
  let shard=self.shards.get(sockets::handle_shard_index(handle))?;
  let slot=sockets::handle_local_slot(handle);
  if slot<sockets::DIRECT_SLOT_OVERFLOW{
   let page=shard.pages[slot>>SOCKET_PAGE_SHIFT].get()?;
   let guard=page[slot&SOCKET_PAGE_MASK].load();
   let direct=guard.as_ref()?;
   if direct.handle()==handle{return Some(f(direct));}
   return None;
  }
  let guard=shard.overflow.read().unwrap_or_else(|p|p.into_inner());
  let direct=guard.get(&handle)?;
  Some(f(direct))
 }
 fn collect_observer_sockets(&self,shard_idx:usize,after:Option<u64>,limit:usize,out:&mut Vec<ObserverResource>){
  let Some(shard)=self.shards.get(shard_idx) else{return;};
  let mut matched:Vec<(u64,Arc<sockets::DirectTcp>)>=Vec::new();
  for cell in shard.pages.iter(){
   if let Some(page)=cell.get(){
    for slot in page.iter(){
     let guard=slot.load();
     if let Some(direct)=guard.as_ref(){
      if !direct.is_materialized()&&!direct.is_closed(){
       let id=direct.handle();
       if after.is_none_or(|a|id>a){matched.push((id,Arc::clone(direct)));}
      }
     }
    }
   }
  }
  {
   let guard=shard.overflow.read().unwrap_or_else(|p|p.into_inner());
   for (&id,direct) in guard.iter(){
    if !direct.is_materialized()&&!direct.is_closed()&&after.is_none_or(|a|id>a){
     matched.push((id,Arc::clone(direct)));
    }
   }
  }
  matched.sort_unstable_by_key(|(id,_)|*id);
  for (id,direct) in matched.into_iter().take(limit){
   if let Some(socket)=direct.observer_socket(){
    out.push(ObserverResource::Socket{id,owner:direct.owner_actor_id(),socket});
   }
  }
 }
 fn close_shard_direct_only(&self,shard_idx:usize){
  let Some(shard)=self.shards.get(shard_idx) else{return;};
  for cell in shard.pages.iter(){
   if let Some(page)=cell.get(){
    for slot in page.iter(){
     let guard=slot.load();
     if let Some(direct)=guard.as_ref(){
      if !direct.is_materialized(){
       let h=direct.handle();
       if let Some(taken)=self.take(h){taken.close_now();}
      }
     }
    }
   }
  }
  let overflow_handles:Vec<u64>={
   let guard=shard.overflow.read().unwrap_or_else(|p|p.into_inner());
   guard.iter().filter(|(_,d)|!d.is_materialized()).map(|(&id,_)|id).collect()
  };
  for h in overflow_handles{
   if let Some(taken)=self.take(h){taken.close_now();}
  }
 }
 fn insert(&self,handle:u64,direct:Arc<sockets::DirectTcp>){
  let Some(shard)=self.shards.get(sockets::handle_shard_index(handle)) else{return;};
  let slot=sockets::handle_local_slot(handle);
  if slot<sockets::DIRECT_SLOT_OVERFLOW{
   let page=shard.pages[slot>>SOCKET_PAGE_SHIFT].get_or_init(DirectSocketShard::alloc_page);
   page[slot&SOCKET_PAGE_MASK].store(Some(direct));
  }else{
   shard.overflow.write().unwrap_or_else(|p|p.into_inner()).insert(handle,direct);
  }
 }
 fn remove(&self,handle:u64){
  let Some(shard)=self.shards.get(sockets::handle_shard_index(handle)) else{return;};
  let slot=sockets::handle_local_slot(handle);
  if slot<sockets::DIRECT_SLOT_OVERFLOW{
   if let Some(page)=shard.pages[slot>>SOCKET_PAGE_SHIFT].get(){
    let cell=&page[slot&SOCKET_PAGE_MASK];
    if cell.load().as_ref().is_some_and(|d|d.handle()==handle){
     cell.store(None);
    }
   }
  }else{
   shard.overflow.write().unwrap_or_else(|p|p.into_inner()).remove(&handle);
  }
 }
 fn clear(&self){
  for shard in self.shards.iter(){
   for cell in shard.pages.iter(){
    if let Some(page)=cell.get(){
     for slot in page.iter(){slot.store(None);}
    }
   }
   shard.overflow.write().unwrap_or_else(|p|p.into_inner()).clear();
   for cell in shard.listener_pages.iter(){
    if let Some(page)=cell.get(){
     for slot in page.iter(){slot.store(None);}
    }
   }
   shard.listener_overflow.write().unwrap_or_else(|p|p.into_inner()).clear();
  }
  self.listener_count.store(0,Ordering::Release);
 }
}
fn reactor_shards_for_workers(workers:usize)->usize{
 if workers<=1{
  1
 }else{
  (workers/2).max(2).next_power_of_two().min(sockets::MAX_DIRECT_POLLER_SHARDS)
 }
}
#[inline]
fn shard_for_handle(shared:&Shared,handle:u64)->usize{
 let n=shared.shards.len();
 if n<=1{0}else{let idx=sockets::handle_shard_index(handle);if idx<n{idx}else{0}}
}
struct RetireFence{actor_id:u64,remaining:AtomicUsize,done:Arc<AtomicBool>}
enum ShardMsg{
 Job(Job),
 AdoptAccepted{job:Job,stream:sockets::AcceptedStream},
 AdoptScoped{source_actor:Arc<ScheduledActor>,target_owner:SocketOwner,reply:Sender<Vec<u64>>},
}
struct PendingAdopt{job:Job,handles:Vec<u64>,protocol:Option<protocols::Context>,rx:Receiver<Vec<u64>>,remaining:usize}
#[derive(Default)]
struct ScopedDirectTable{
 by_handle:HashMap<u64,SocketOwner,std::hash::BuildHasherDefault<FastU64Hasher>>,
 by_actor:HashMap<u64,std::collections::HashSet<u64,std::hash::BuildHasherDefault<FastU64Hasher>>,std::hash::BuildHasherDefault<FastU64Hasher>>,
}
impl ScopedDirectTable{
 #[inline]
 fn is_empty(&self)->bool{self.by_handle.is_empty()}
 fn insert(&mut self,handle:u64,owner:SocketOwner){
  if let Some(prev)=self.by_handle.insert(handle,owner.clone()){
   if prev.actor_id!=0&&prev.actor_id!=owner.actor_id{
    if let Some(set)=self.by_actor.get_mut(&prev.actor_id){
     set.remove(&handle);
     if set.is_empty(){self.by_actor.remove(&prev.actor_id);}
    }
   }
  }
  if owner.actor_id!=0{
   self.by_actor.entry(owner.actor_id).or_default().insert(handle);
  }
 }
 fn remove(&mut self,handle:&u64)->Option<SocketOwner>{
  let removed=self.by_handle.remove(handle)?;
  if removed.actor_id!=0{
   if let Some(set)=self.by_actor.get_mut(&removed.actor_id){
    set.remove(handle);
    if set.is_empty(){self.by_actor.remove(&removed.actor_id);}
   }
  }
  Some(removed)
 }
 fn take_actor_handles(&mut self,actor_id:u64)->Vec<u64>{
  let Some(set)=self.by_actor.remove(&actor_id) else{return Vec::new();};
  let mut out=Vec::with_capacity(set.len());
  for h in set{
   if self.by_handle.remove(&h).is_some(){out.push(h);}
  }
  out
 }
 #[inline]
 fn iter(&self)->std::collections::hash_map::Iter<'_,u64,SocketOwner>{
  self.by_handle.iter()
 }
}
struct ShardHandle{
 sender:tokio::sync::mpsc::UnboundedSender<ShardMsg>,
 observer:SyncSender<ObserverQuery>,
 waker:WakeHandle,
 io_sleeping:AtomicBool,
 abandoned:Mutex<Vec<u64>>,
 has_retiring:AtomicBool,
 retiring:Mutex<Vec<Arc<RetireFence>>>,
 allocator:Arc<sockets::HandleAllocator>,
 has_scoped_direct:AtomicBool,
 scoped_direct:Mutex<ScopedDirectTable>,
 direct_only_sockets:AtomicUsize,
 sockets:AtomicUsize,
}
struct Shared{
 stores:store::Stores,
 file_pool:std::sync::OnceLock<EffectExecutor>,
 root_dir:std::sync::OnceLock<cap_std::fs::Dir>,
 files:filesystem::Files,
 shards:Box<[ShardHandle]>,
 protocols:Arc<protocols::ProtocolHub>,
 next_shard:AtomicUsize,
 next_accept_shard:AtomicUsize,
 closed:AtomicBool,budget:Budget,
 slots:sockets::SocketSlots,
 direct_poller:Arc<sockets::DirectPoller>,
 direct_sockets:Arc<DirectSocketTable>,
 config:Config,process:crate::process::Context,submitted:AtomicU64,delivered:AtomicU64,discarded:AtomicU64,
 has_retiring_budget:AtomicBool,
 retiring_budget:Mutex<Vec<(u64,Arc<AtomicBool>)>>,
}
struct Reservation{shared:Arc<Shared>,bytes:usize,actor:u64,business:bool}
impl Drop for Reservation{fn drop(&mut self){self.shared.budget.release(self.actor,self.bytes,self.business);}}
#[derive(Clone)]
struct Permit{shared:Arc<Shared>,_reservation:Arc<Reservation>}
struct Job{effect:Effect,permit:Permit,socket_handle:Option<u64>,target:Option<Weak<ScheduledActor>>,deadline:Instant,unbounded_accept:bool}
struct Blocking{job:Job,cancel:Arc<AtomicBool>}
struct BlockingDone{opened:Option<filesystem::UnpublishedFile>,id:u64,result:Result<Value,String>,_permit:Permit}
struct Completed{opened:Option<filesystem::UnpublishedFile>,protocol:Option<protocols::Context>,reply:Option<Reply>,_permit:Permit,socket:Option<u64>,resource:Option<u64>,adopted:Vec<u64>}
impl Completed{
 fn try_publish(mut self,shared:&Shared)->Option<Self>{
  match self.reply.take().unwrap().try_deliver(){
   Ok(_)=>{
    if let Some(mut file)=self.opened.take(){file.publish();}
    if let Some(context)=&mut self.protocol{context.publish();}
    self.socket=None;self.adopted.clear();shared.delivered.fetch_add(1,Ordering::Relaxed);
    None
   },
   Err((WaitError::BufferFull,reply))=>{self.reply=Some(reply);Some(self)},
   Err(_)=>{shared.discarded.fetch_add(1,Ordering::Relaxed);None},
  }
 }
}
impl Drop for Completed{
 fn drop(&mut self){if let Some(reply)=&self.reply{reply.cancel_wait();}
if let Some(handle)=self.socket.take(){self.adopted.push(handle);}
if !self.adopted.is_empty(){
 let shared=&self._permit.shared;
 for handle in self.adopted.drain(..){
  let shard=&shared.shards[shard_for_handle(shared,handle)];
  lock(&shard.abandoned).push(handle);
  let _=shard.waker.wake();
 }
}}
}
pub(crate) enum DirectConnectStart{
 Connected(u64,Arc<sockets::DirectTcp>),
 Armed(u64,Arc<sockets::DirectTcp>),
}
#[derive(Clone)]
pub(crate) struct Handle{shared:Arc<Shared>}
impl Handle{
 /// An asynchronous fence: acknowledgement follows actual OS socket close
 /// on every I/O shard, not merely removal from the Actor registry.
 pub(crate) fn retire_actor(&self,id:u64)->Arc<AtomicBool>{
  let done=Arc::new(AtomicBool::new(false));
  let fence=Arc::new(RetireFence{actor_id:id,remaining:AtomicUsize::new(self.shared.shards.len()),done:Arc::clone(&done)});
  for shard in self.shared.shards.iter(){
   lock(&shard.retiring).push(Arc::clone(&fence));
   shard.has_retiring.store(true,Ordering::Release);
   let _=shard.waker.wake();
  }
  done
 }
 pub(crate) fn lookup_direct_tcp(&self,handle:u64)->Option<Arc<sockets::DirectTcp>>{
  self.shared.direct_sockets.get(handle)
 }
 pub(crate) fn lookup_direct_listener(&self,handle:u64)->Option<Arc<sockets::DirectListener>>{
  self.shared.direct_sockets.get_listener(handle)
 }
 pub(crate) fn register_direct_accepted(
  &self,
  stream:sockets::DirectAcceptedStream,
  slot:sockets::SocketSlot,
  actor:&Arc<ScheduledActor>,
  options:Option<crate::owned_async::Options>,
 )->(u64,Arc<sockets::DirectTcp>){
  let shard_count=self.shared.shards.len();
  let target=if shard_count<=1{0}
   else if let Some(hint)=stream.symmetric_shard_hint(){hint%shard_count}
   else{self.shared.next_accept_shard.fetch_add(1,Ordering::Relaxed)%shard_count};
  let shard=&self.shared.shards[target];
  let handle=shard.allocator.alloc();
  let direct=sockets::DirectTcp::from_accepted_direct(stream,handle,actor.id(),slot,Arc::clone(&self.shared.direct_poller));
  self.shared.direct_sockets.insert(handle,Arc::clone(&direct));
  if let Some(owner)=options.and_then(|o|{
   let ow=SocketOwner::for_options(Some(o),actor);
   ow.scope.is_some().then_some(ow)
  }){
   lock(&shard.scoped_direct).insert(handle,owner);
   shard.has_scoped_direct.store(true,Ordering::Release);
  }
  shard.direct_only_sockets.fetch_add(1,Ordering::Relaxed);
  (handle,direct)
 }
 pub(crate) fn start_direct_connect<F>(
  &self,
  addr:SocketAddr,
  actor_id:u64,
  deadline:Option<Instant>,
  ticket:sockets::DirectReadTicket,
  make_hook:F,
 )->Result<DirectConnectStart,io::Error>
 where F:FnOnce()->Arc<dyn sockets::DirectReadHook>
 {
  if self.shared.closed.load(Ordering::Acquire){
   return Err(io::Error::new(io::ErrorKind::Interrupted,"standard I/O closed"));
  }
  let slot=self.shared.slots.acquire()?;
  let shard_count=self.shared.shards.len();
  let mut allocated:Option<(usize,u64)>=None;
  match sockets::DirectTcp::start_direct_connect_sharded(
   addr,actor_id,slot,Arc::clone(&self.shared.direct_poller),deadline,ticket,make_hook,
   |hint|{
    let target=if shard_count<=1{0}
     else if let Some(h)=hint{h%shard_count}
     else{self.shared.next_shard.fetch_add(1,Ordering::Relaxed)%shard_count};
    let h=self.shared.shards[target].allocator.alloc();
    allocated=Some((target,h));
    h
   },
  ){
   sockets::DirectConnectArm::Connected(direct)=>{
    let handle=allocated.expect("direct connect allocated handle").1;
    self.shared.direct_sockets.insert(handle,Arc::clone(&direct));
    Ok(DirectConnectStart::Connected(handle,direct))
   }
   sockets::DirectConnectArm::Armed(direct)=>{
    let handle=allocated.expect("direct connect allocated handle").1;
    self.shared.direct_sockets.insert(handle,Arc::clone(&direct));
    Ok(DirectConnectStart::Armed(handle,direct))
   }
   sockets::DirectConnectArm::Err(err)=>{
    if let Some((target,handle))=allocated{
     self.shared.shards[target].allocator.release(handle);
    }
    Err(err)
   }
  }
 }
 pub(crate) fn start_direct_connect_tls<F>(
  &self,
  addr:SocketAddr,
  server_name:&str,
  ca:Option<&str>,
  actor_id:u64,
  deadline:Option<Instant>,
  ticket:sockets::DirectReadTicket,
  make_hook:F,
 )->Result<DirectConnectStart,io::Error>
 where F:FnOnce()->Arc<dyn sockets::DirectReadHook>
 {
  if self.shared.closed.load(Ordering::Acquire){
   return Err(io::Error::new(io::ErrorKind::Interrupted,"standard I/O closed"));
  }
  let slot=self.shared.slots.acquire()?;
  let shard_count=self.shared.shards.len();
  let target=if shard_count<=1{0}else{self.shared.next_shard.fetch_add(1,Ordering::Relaxed)%shard_count};
  let shard=&self.shared.shards[target];
  let handle=shard.allocator.alloc();
  match sockets::DirectTcp::start_direct_connect_tls(addr,server_name,ca,handle,actor_id,slot,Arc::clone(&self.shared.direct_poller),deadline,ticket,make_hook){
   sockets::DirectConnectArm::Connected(direct)=>{
    self.shared.direct_sockets.insert(handle,Arc::clone(&direct));
    Ok(DirectConnectStart::Connected(handle,direct))
   }
   sockets::DirectConnectArm::Armed(direct)=>{
    self.shared.direct_sockets.insert(handle,Arc::clone(&direct));
    Ok(DirectConnectStart::Armed(handle,direct))
   }
   sockets::DirectConnectArm::Err(err)=>{
    shard.allocator.release(handle);
    Err(err)
   }
  }
 }
 pub(crate) fn finish_direct_connect_owner(
  &self,
  handle:u64,
  actor:&Arc<ScheduledActor>,
  options:Option<crate::owned_async::Options>,
 ){
  let shard=&self.shared.shards[shard_for_handle(&self.shared,handle)];
  if let Some(owner)=options.and_then(|o|{
   let ow=SocketOwner::for_options(Some(o),actor);
   ow.scope.is_some().then_some(ow)
  }){
   lock(&shard.scoped_direct).insert(handle,owner);
   shard.has_scoped_direct.store(true,Ordering::Release);
  }
  shard.direct_only_sockets.fetch_add(1,Ordering::Relaxed);
 }
 pub(crate) fn abort_direct_connect(&self,handle:u64,direct:&Arc<sockets::DirectTcp>){
  let _=self.shared.direct_sockets.take(handle);
  direct.close_now();
  let shard=&self.shared.shards[shard_for_handle(&self.shared,handle)];
  if shard.has_scoped_direct.load(Ordering::Acquire){
   let mut scoped=lock(&shard.scoped_direct);
   scoped.remove(&handle);
   if scoped.is_empty(){shard.has_scoped_direct.store(false,Ordering::Release);}
  }
  shard.allocator.release(handle);
 }
 #[inline]
 pub(crate) fn lookup_direct_udp(&self, handle: u64) -> Option<Arc<sockets::DirectUdp>> {
  self.shared.protocols.lookup_direct_udp(handle)
 }
 #[inline]
 pub(crate) fn lookup_direct_ws(&self, handle: u64, actor_id: u64) -> Option<Arc<DirectWsSession>> {
  self.shared.protocols.lookup_direct_ws(handle, actor_id)
 }
 #[inline]
 pub(crate) fn close_protocol_handle(&self, handle: u64, module: &'static str, actor_id: u64) {
  self.shared.protocols.close_protocol_handle(handle, module, actor_id);
 }
 #[inline]
 pub(crate) fn is_closed(&self) -> bool {
  self.shared.closed.load(Ordering::Acquire)
 }
 #[allow(clippy::too_many_arguments)]
 pub(crate) fn try_protocol_inline_or_park(
  &self,
  callee:&str,
  arguments:&[Value],
  result_shape:Option<&ValueShape>,
  actor:&Arc<ScheduledActor>,
  options:Option<crate::owned_async::Options>,
  deadline:Option<Instant>,
  deadline_is_fault:bool,
  can_direct_park:bool,
  arm_direct:impl FnOnce()->u64,
 )->ProtocolInlineOutcome{
  if !protocols::ProtocolHub::is_sync_inline_candidate(callee){return ProtocolInlineOutcome::Fallback;}
  if builtins::protocol_signature(callee).is_none(){return ProtocolInlineOutcome::Fallback;}
  if self.shared.closed.load(Ordering::Acquire){return ProtocolInlineOutcome::Ready(Err(Fault::Cancelled));}
  if let Err(fault)=protocols::admission_parts(callee,arguments,result_shape,&self.shared.config){
   return ProtocolInlineOutcome::Ready(Err(fault));
  }
  let owner=SocketOwner::for_options(options,actor);
  let out=self.shared.protocols.try_run_inline_or_park(
   callee,
   arguments,
   owner,
   self.shared.config.max_bytes,
   &self.shared,
   actor,
   deadline,
   deadline_is_fault,
   can_direct_park,
   arm_direct,
  );
  if !matches!(out,ProtocolInlineOutcome::Fallback){
   self.shared.submitted.fetch_add(1,Ordering::Relaxed);
  }
  out
 }
 pub(crate) fn try_store_read_inline(
  &self,
  callee:&str,
  arguments:&[Value],
  result_shape:Option<&ValueShape>,
 )->Option<Result<Value,Fault>>{
  if !matches!(callee,builtins::STORE_GET|builtins::STORE_READ){return None;}
  if self.shared.closed.load(Ordering::Acquire){return Some(Err(Fault::Cancelled));}
  let valid_args=match (callee,arguments){
   (builtins::STORE_GET,[Value::U64(_),Value::Bytes(b)])=>b.len()<=self.shared.config.max_bytes,
   (builtins::STORE_READ,[Value::U64(_),Value::U64(_)])=>true,
   _=>false,
  };
  if !valid_args{return None;}
  let valid_shape=matches!(
   result_shape,
   Some(ValueShape::Result(ok,err))
    if matches!(ok.as_ref(),ValueShape::Option(inner) if **inner==ValueShape::Binary)
    && **err==ValueShape::HeapText
  );
  if !valid_shape{return None;}
  let res=self.shared.stores.try_read_inline(&self.shared,callee,arguments)?;
  self.shared.submitted.fetch_add(1,Ordering::Relaxed);
  let val=match res{
   Ok(v)=>Value::Ok(Box::new(v)),
   Err(msg)=>Value::Err(Box::new(Value::Text(msg))),
  };
  Some(Ok(val))
 }
 /// Zero-hop inline fast path for `std::net::resolve` when `host` is a numeric
 /// IP literal (`127.0.0.1`, `::1`, etc.). Avoids cross-thread DNS pool dispatch
 /// while preserving identical validation and output formatting.
 pub(crate) fn try_dns_resolve_inline(
  &self,
  callee:&str,
  arguments:&[Value],
  result_shape:Option<&ValueShape>,
 )->Option<Result<Value,Fault>>{
  if callee!=builtins::DNS_RESOLVE{return None;}
  if self.shared.closed.load(Ordering::Acquire){return Some(Err(Fault::Cancelled));}
  let valid_shape=matches!(
   result_shape,
   Some(ValueShape::Result(ok,err))
    if matches!(ok.as_ref(),ValueShape::Vector(inner) if **inner==ValueShape::HeapText)
    && **err==ValueShape::HeapText
  );
  if !valid_shape{return None;}
  let [Value::Text(host),Value::U64(port)]=arguments else{return None;};
  if host.is_empty()||host.len()>253||!host.is_ascii()
   ||host.bytes().any(|b|b.is_ascii_control()||b==b' '||b==b'\0')
   ||*port==0||*port>65535
  {
   return None;
  }
  let ip=host.parse::<std::net::IpAddr>().ok()?;
  self.shared.submitted.fetch_add(1,Ordering::Relaxed);
  let addr=SocketAddr::new(ip,*port as u16).to_string();
  Some(Ok(Value::Ok(Box::new(Value::Vector{elements:vec![Value::Text(addr)].into(),capacity:1}))))
 }
 pub(crate) fn try_dns_resolve_inline_raw(&self,host:&str,port:u64)->Option<Result<String,Fault>>{
  let mut buf=[0u8;64];
  match self.try_dns_resolve_inline_buf(host,port,&mut buf)?{
   Ok(n)=>Some(Ok(unsafe{std::str::from_utf8_unchecked(&buf[..n])}.to_owned())),
   Err(fault)=>Some(Err(fault)),
  }
 }
 pub(crate) fn try_dns_resolve_inline_buf(&self,host:&str,port:u64,out:&mut [u8;64])->Option<Result<usize,Fault>>{
  if self.shared.closed.load(Ordering::Acquire){return Some(Err(Fault::Cancelled));}
  if host.is_empty()||host.len()>253||port==0||port>65535{
   return None;
  }
  let bytes=host.as_bytes();
  // Fast zero-alloc IPv4 literal path (e.g. "127.0.0.1"): canonical dotted-quad
  // with no leading zeros can be copied verbatim + ':' + decimal port.
  if bytes.len()<=15&&bytes[0].is_ascii_digit(){
   let mut octets=0u8;
   let mut val=0u16;
   let mut digits=0u8;
   let mut leading_zero=false;
   let mut ok=true;
   for &b in bytes{
    if b==b'.'{
     if digits==0||octets>=3{ok=false;break;}
     octets+=1;val=0;digits=0;leading_zero=false;
    }else if b.is_ascii_digit(){
     if digits==1&&leading_zero{ok=false;break;}
     if digits==0&&b==b'0'{leading_zero=true;}
     val=val*10+(b-b'0') as u16;
     digits+=1;
     if val>255||digits>3{ok=false;break;}
    }else{
     ok=false;break;
    }
   }
   if ok&&octets==3&&digits>0{
    self.shared.submitted.fetch_add(1,Ordering::Relaxed);
    let mut pos=bytes.len();
    out[..pos].copy_from_slice(bytes);
    out[pos]=b':';
    pos+=1;
    let mut p=port as u16;
    let mut pbuf=[0u8;5];
    let mut plen=0usize;
    while p>0{
     pbuf[plen]=b'0'+(p%10) as u8;
     p/=10;
     plen+=1;
    }
    for i in 0..plen{
     out[pos+i]=pbuf[plen-1-i];
    }
    return Some(Ok(pos+plen));
   }
  }
  if !host.is_ascii()||bytes.iter().any(|&b|b.is_ascii_control()||b==b' '||b==b'\0'){
   return None;
  }
  let ip=host.parse::<std::net::IpAddr>().ok()?;
  self.shared.submitted.fetch_add(1,Ordering::Relaxed);
  use std::io::Write;
  let mut cursor=std::io::Cursor::new(&mut out[..]);
  write!(cursor,"{}",SocketAddr::new(ip,port as u16)).ok()?;
  Some(Ok(cursor.position() as usize))
 }
 pub(crate) fn try_store_get_inline_raw(
  &self,
  handle:u64,
  key:&[u8],
 )->Option<Result<Result<Option<celc_mir::sum_layout::SharedBytes>,String>,Fault>>{
  if self.shared.closed.load(Ordering::Acquire){return Some(Err(Fault::Cancelled));}
  if key.len()>self.shared.config.max_bytes{return None;}
  let res=self.shared.stores.try_get_inline_raw(&self.shared,handle,key);
  self.shared.submitted.fetch_add(1,Ordering::Relaxed);
  Some(Ok(res))
 }
 pub(crate) fn try_store_read_seq_inline_raw(
  &self,
  handle:u64,
  seq:u64,
 )->Option<Result<Result<Option<celc_mir::sum_layout::SharedBytes>,String>,Fault>>{
  if self.shared.closed.load(Ordering::Acquire){return Some(Err(Fault::Cancelled));}
  let res=self.shared.stores.try_read_seq_inline_raw(&self.shared,handle,seq);
  self.shared.submitted.fetch_add(1,Ordering::Relaxed);
  Some(Ok(res))
 }
 pub(crate) fn try_store_put_inline_raw(
  &self,
  handle:u64,
  key:&[u8],
  value:&[u8],
 )->Option<Result<Result<bool,String>,Fault>>{
  if self.shared.closed.load(Ordering::Acquire){return Some(Err(Fault::Cancelled));}
  if key.len().saturating_add(value.len())>self.shared.config.max_bytes{return None;}
  let res=self.shared.stores.try_put_inline_raw(handle,key,value);
  self.shared.submitted.fetch_add(1,Ordering::Relaxed);
  Some(Ok(res))
 }
 pub(crate) fn try_store_append_inline_raw(
  &self,
  handle:u64,
  value:&[u8],
 )->Option<Result<Result<u64,String>,Fault>>{
  if self.shared.closed.load(Ordering::Acquire){return Some(Err(Fault::Cancelled));}
  if value.len()>self.shared.config.max_bytes{return None;}
  let res=self.shared.stores.try_append_inline_raw(handle,value);
  self.shared.submitted.fetch_add(1,Ordering::Relaxed);
  Some(Ok(res))
 }
 pub(crate) fn try_store_remove_inline_raw(
  &self,
  handle:u64,
  key:&[u8],
 )->Option<Result<Result<bool,String>,Fault>>{
  if self.shared.closed.load(Ordering::Acquire){return Some(Err(Fault::Cancelled));}
  if key.len()>self.shared.config.max_bytes{return None;}
  let res=self.shared.stores.try_remove_inline_raw(handle,key);
  self.shared.submitted.fetch_add(1,Ordering::Relaxed);
  Some(Ok(res))
 }
 pub(crate) fn try_direct_close(&self,handle:u64)->Option<bool>{
  let direct=self.shared.direct_sockets.take(handle)?;
  let closed=direct.close_now();
  let shard=&self.shared.shards[shard_for_handle(&self.shared,handle)];
  if !direct.is_materialized(){
   shard.direct_only_sockets.fetch_sub(1,Ordering::Relaxed);
   if shard.has_scoped_direct.load(Ordering::Acquire){
    let mut scoped=lock(&shard.scoped_direct);
    scoped.remove(&handle);
    if scoped.is_empty(){shard.has_scoped_direct.store(false,Ordering::Release);}
   }
   shard.allocator.release(handle);
  }else{
   lock(&shard.abandoned).push(handle);
   let _=shard.waker.wake();
  }
  Some(closed)
 }
 pub(crate) fn try_direct_close_for_actor(&self,actor_id:u64,handle:u64)->Option<bool>{
  let ok=self.shared.direct_sockets.with_direct(handle,|d|!d.is_materialized()&&d.owner_actor_id()==actor_id).unwrap_or(false);
  if !ok{return None;}
  let direct=self.shared.direct_sockets.take(handle)?;
  if direct.is_materialized()||direct.owner_actor_id()!=actor_id{
   self.shared.direct_sockets.insert(handle,direct);
   return None;
  }
  let closed=direct.close_now();
  let shard=&self.shared.shards[shard_for_handle(&self.shared,handle)];
  shard.direct_only_sockets.fetch_sub(1,Ordering::Relaxed);
  if shard.has_scoped_direct.load(Ordering::Acquire){
   let mut scoped=lock(&shard.scoped_direct);
   scoped.remove(&handle);
   if scoped.is_empty(){shard.has_scoped_direct.store(false,Ordering::Release);}
  }
  shard.allocator.release(handle);
  Some(closed)
 }
 pub(crate) fn close_direct_owned(&self,handle:u64,actor_id:u64){
  let is_mine=self.shared.direct_sockets.with_direct(handle,|d|!d.is_materialized()&&d.owner_actor_id()==actor_id).unwrap_or(false);
  if !is_mine{return;}
  let Some(direct)=self.shared.direct_sockets.take(handle) else{return;};
  if direct.is_materialized()||direct.owner_actor_id()!=actor_id{
   self.shared.direct_sockets.insert(handle,direct);
   return;
  }
  direct.close_now();
  let shard=&self.shared.shards[shard_for_handle(&self.shared,handle)];
  shard.direct_only_sockets.fetch_sub(1,Ordering::Relaxed);
  if shard.has_scoped_direct.load(Ordering::Acquire){
   let mut scoped=lock(&shard.scoped_direct);
   scoped.remove(&handle);
   if scoped.is_empty(){shard.has_scoped_direct.store(false,Ordering::Release);}
  }
  shard.allocator.release(handle);
 }
 pub(crate) fn try_direct_transfer(
  &self,
  handle:u64,
  caller:&Arc<ScheduledActor>,
  target:&Arc<ScheduledActor>,
  options:Option<crate::owned_async::Options>,
 )->Option<Result<(),String>>{
  let direct=self.shared.direct_sockets.get(handle)?;
  if direct.is_materialized(){return None;}
  if direct.owner_actor_id()!=caller.id(){
   return Some(Err("only the current socket controller may transfer ownership".into()));
  }
  if target.is_closed(){
   return Some(Err("socket target Actor is closed".into()));
  }
  if !direct.is_idle_for_transfer(){
   return None;
  }
  direct.set_owner(target.id());
  direct.fence();
  caller.remove_owned_direct_socket(handle);
  target.add_owned_direct_socket(handle);
  self.update_scoped_direct_owner(handle,target,options);
  Some(Ok(()))
 }
 fn update_scoped_direct_owner(&self,handle:u64,target:&Arc<ScheduledActor>,options:Option<crate::owned_async::Options>){
  let shard=&self.shared.shards[shard_for_handle(&self.shared,handle)];
  let new_scoped=options.and_then(|o|{
   let ow=SocketOwner::for_options(Some(o),target);
   ow.scope.is_some().then_some(ow)
  });
  if new_scoped.is_some()||shard.has_scoped_direct.load(Ordering::Acquire){
   let mut scoped=lock(&shard.scoped_direct);
   if let Some(ow)=new_scoped{
    scoped.insert(handle,ow);
    shard.has_scoped_direct.store(true,Ordering::Release);
   }else{
    scoped.remove(&handle);
    if scoped.is_empty(){shard.has_scoped_direct.store(false,Ordering::Release);}
   }
  }
 }
 /// Lock-free in-worker transfer when `caller` already holds its own `State` mutex.
 /// Uses `try_add_owned_direct_socket` on `target` to avoid any ABBA lock-order cycle;
 /// returns `None` to fall back to the `local_actor` thread if `target` is contended or
 /// the socket is materialized / non-idle.
 pub(crate) fn try_direct_transfer_inline(
  &self,
  handle:u64,
  caller_id:u64,
  target:&Arc<ScheduledActor>,
  options:Option<crate::owned_async::Options>,
 )->Option<Result<(),String>>{
  let direct=self.shared.direct_sockets.get(handle)?;
  if direct.is_materialized(){return None;}
  if direct.owner_actor_id()!=caller_id{
   return Some(Err("only the current socket controller may transfer ownership".into()));
  }
  if target.is_closed(){
   return Some(Err("socket target Actor is closed".into()));
  }
  if !direct.is_idle_for_transfer(){
   return None;
  }
  if target.id()!=caller_id&&!target.try_add_owned_direct_socket(handle){
   return None;
  }
  direct.set_owner(target.id());
  direct.fence();
  self.update_scoped_direct_owner(handle,target,options);
  Some(Ok(()))
 }
 pub(crate) fn max_bytes(&self)->usize{
  self.shared.config.max_bytes
 }
 pub(crate) fn stats(&self)->Stats{self.read_stats()}
 pub(crate) fn observer_stats(&self)->Option<(Stats,&Config)>{Some((self.read_stats(),&self.shared.config))}
 pub(crate) async fn observer_page(&self,ports:bool,after:Option<u64>,limit:usize)->Option<Vec<ObserverResource>>{
  let limit=limit.min(65);
  if ports{
   return self.shared.protocols.observer_page(after,limit);
  }
  if self.shared.shards.len()==1{
   let (reply,rx)=tokio::sync::oneshot::channel();
   self.shared.shards[0].observer.try_send(ObserverQuery{ports,after,limit,reply}).ok()?;
   self.shared.shards[0].waker.wake().ok()?;
   return tokio::time::timeout(Duration::from_millis(250),rx).await.ok()?.ok()?;
  }
  let mut receivers=Vec::with_capacity(self.shared.shards.len());
  for shard in self.shared.shards.iter(){
   let (reply,rx)=tokio::sync::oneshot::channel();
   shard.observer.try_send(ObserverQuery{ports:false,after,limit,reply}).ok()?;
   let _=shard.waker.wake();
   receivers.push(rx);
  }
  let deadline=tokio::time::Instant::now()+Duration::from_millis(250);
  let mut combined=Vec::new();
  for rx in receivers{
   let page=tokio::time::timeout_at(deadline,rx).await.ok()?.ok()??;
   combined.extend(page);
  }
  combined.sort_by_key(|res|match res{
   ObserverResource::Socket{id,..}|ObserverResource::Port{id,..}=>*id,
  });
  combined.truncate(limit);
  Some(combined)
 }
 fn read_stats(&self)->Stats{
  let sockets:usize=self.shared.shards.iter().map(|s|s.sockets.load(Ordering::Acquire)+s.direct_only_sockets.load(Ordering::Acquire)).sum::<usize>()+self.shared.protocols.len();
  Stats{inflight:self.shared.budget.inflight.load(Ordering::Relaxed),business_inflight:self.shared.budget.business.load(Ordering::Relaxed),request_bytes:self.shared.budget.bytes.load(Ordering::Relaxed),submitted:self.shared.submitted.load(Ordering::Relaxed),
   delivered:self.shared.delivered.load(Ordering::Relaxed),discarded:self.shared.discarded.load(Ordering::Relaxed),
   closed:self.shared.closed.load(Ordering::Acquire),sockets}
 }
 #[allow(clippy::result_large_err)] // Admission returns the original linear effect on backpressure.
 pub(crate) fn try_submit(&self,effect:Effect)->Result<(),(Fault,Effect)>{
  self.submit(effect,None)
 }
 #[expect(clippy::result_large_err)] // Admission must return the original effect on backpressure.
 pub(crate) fn try_transfer(&self,mut effect:Effect,socket:u64,target:Weak<ScheduledActor>)->Result<(),(Fault,Effect)>{
  effect.transfer_request(socket);self.submit(effect,Some(target))
 }
 #[expect(clippy::result_large_err)] // Admission must return the original effect on backpressure.
 pub(crate) fn try_adopt(&self,mut effect:Effect,source:Weak<ScheduledActor>)->Result<(),(Fault,Effect)>{effect.adopt_request();self.submit(effect,Some(source))}
 #[allow(clippy::result_large_err)]
 fn submit(&self,mut effect:Effect,target:Option<Weak<ScheduledActor>>)->Result<(),(Fault,Effect)>{
  let deadline=match effect.io_deadline(){Ok(at)=>at,Err(fault)=>return Err((fault,effect))};
  let bytes=match admission(&effect,&self.shared.config){Ok(bytes)=>bytes,Err(fault)=>return Err((fault,effect))};
  let actor=effect.socket_owner().upgrade().map_or(0,|actor|actor.id());
  let business=!effect.execution_options().shared.is_some_and(|budget|budget.is_control());
  if self.shared.closed.load(Ordering::Acquire){return Err((Fault::Cancelled,effect));}
  self.shared.budget.reserve(actor,bytes,business);
  let permit=Permit{shared:Arc::clone(&self.shared),_reservation:Arc::new(Reservation{shared:Arc::clone(&self.shared),bytes,actor,business})};
  if self.shared.closed.load(Ordering::Acquire){drop(permit);return Err((Fault::Cancelled,effect));}
  let callee=effect.request().callee.as_str();
  if builtins::protocol_signature(callee).is_some(){
   let unbounded_accept=effect.unbounded_service_accept();
   let job=Job{effect,permit,socket_handle:None,target,deadline,unbounded_accept};
   self.shared.submitted.fetch_add(1,Ordering::Relaxed);
   self.shared.protocols.submit(job);
   return Ok(());
  }
  if callee==builtins::OS_GETENV{
   let unbounded_accept=effect.unbounded_service_accept();
   let mut job=Job{effect,permit,socket_handle:None,target,deadline,unbounded_accept};
   self.shared.submitted.fetch_add(1,Ordering::Relaxed);
   if !live(&self.shared,&job.effect){job.effect.cancel_wait();return Ok(());}
   if !job.effect.begin_submission(){return Ok(());}
   let result=match job.effect.take_arguments().into_iter().next(){
    Some(Value::Text(key))=>Ok(self.shared.config.environment.get(&key).map_or(Value::None,|v|Value::Some(Box::new(Value::Text(v.clone()))))),
    _=>Err("expected environment key".into()),
   };
   if let Some(reply)=complete(job,result){self.shared.protocols.publish_completed(reply);}
   return Ok(());
  }
  if !builtins::is_socket(callee)
   &&callee!=TRANSFER
   &&callee!=ADOPT
   &&callee!=builtins::TCP_EXCHANGE
   &&callee!=builtins::DNS_RESOLVE
   &&callee!=builtins::INPUT_LINE
   &&callee!=builtins::INPUT_CHARS
  {
   let unbounded_accept=effect.unbounded_service_accept();
   let mut job=Job{effect,permit,socket_handle:None,target,deadline,unbounded_accept};
   self.shared.submitted.fetch_add(1,Ordering::Relaxed);
   if !live(&self.shared,&job.effect){job.effect.cancel_wait();return Ok(());}
   if job.deadline<=Instant::now(){
    if job.effect.begin_submission(){
     if let Some(reply)=complete(job,Err("operation timed out".into())){self.shared.protocols.publish_completed(reply);}
    }
    return Ok(());
   }
   if !job.effect.begin_submission(){return Ok(());}
   let pool=if let Some(exec)=self.shared.file_pool.get(){
    exec
   }else{
    match EffectExecutor::unbounded(self.shared.config.file_workers){
     Ok(exec)=>{let _=self.shared.file_pool.set(exec);self.shared.file_pool.get().unwrap()}
     Err(error)=>{
      if let Some(reply)=complete(job,Err(error.into())){self.shared.protocols.publish_completed(reply);}
      return Ok(());
     }
    }
   };
   let callee_owned=job.effect.request().callee.clone();
   let arguments=job.effect.take_arguments();
   let state=Arc::clone(&self.shared);
   let _=pool.handle().try_submit(move||{
    let cancel=AtomicBool::new(false);
    let result=if !live(&state,&job.effect)||Instant::now()>=deadline{
     Err("operation timed out or cancelled before execution".into())
    }else{
     file_operation(&state,&callee_owned,arguments,&cancel,deadline).map_err(|error|error.to_string())
    };
    let opened=match (callee_owned.as_str(),&result){
     (builtins::FILE_OPEN|builtins::STORE_OPEN,Ok(Value::U64(id)))=>Some(filesystem::UnpublishedFile::new(state.clone(),*id,callee_owned==builtins::STORE_OPEN)),
     _=>None,
    };
    if let Some(mut reply)=complete(job,result){
     reply.opened=opened;
     state.protocols.publish_completed(reply);
    }
   });
   return Ok(());
  }
  let is_socket=builtins::is_socket(callee);
  let socket_handle=if is_socket||callee==TRANSFER{match effect.request().arguments.first(){Some(Value::U64(handle))=>Some(*handle),_=>None}}else{None};
  let shard_idx=if self.shared.shards.len()==1||callee==ADOPT{
   0
  }else if let Some(handle)=socket_handle{
   shard_for_handle(&self.shared,handle)
  }else{
   self.shared.next_shard.fetch_add(1,Ordering::Relaxed)%self.shared.shards.len()
  };
  let unbounded_accept=effect.unbounded_service_accept();
  let job=Job{effect,permit,socket_handle,target,deadline,unbounded_accept};
  let shard=&self.shared.shards[shard_idx];
  let result=shard.sender.send(ShardMsg::Job(job)).map_err(|e|match e.0{ShardMsg::Job(job)=>job,_=>unreachable!()});
  match result{
   Ok(())=>{
    self.shared.submitted.fetch_add(1,Ordering::Relaxed);
    if shard.io_sleeping.load(Ordering::SeqCst){let _=shard.waker.wake();}
    Ok(())
   },
   Err(job)=>{
    let Job{effect,permit,..}=job;drop(permit);Err((Fault::Cancelled,effect))
   },
  }
 }
 fn close(&self){
  self.shared.closed.store(true,Ordering::Release);
  for shard in self.shared.shards.iter(){
   let _=shard.waker.wake();
  }
 }
}
struct DirectIdlePoll{
 direct_poller:Arc<sockets::DirectPoller>,
 poll_table:Arc<DirectSocketTable>,
 protocols:Arc<protocols::ProtocolHub>,
}
impl DirectIdlePoll{
 #[inline]
 fn wake_ready_events(&self,events:&[std::mem::MaybeUninit<sockets::DirectPollEvent>],n:usize)->bool{
  let mut woken=false;
  for slot in &events[..n]{
   let ev=unsafe{slot.assume_init()};
   if (ev.handle&(1u64<<63))!=0{
    if ev.readable&&self.protocols.wake_direct_protocol(ev.handle){
     woken=true;
    }
    continue;
   }
   let matched=self.poll_table.with_direct(ev.handle,|direct|{
    let mut w=false;
    if ev.readable&&direct.wake_direct_reader(true,false){w=true;}
    if ev.writable&&direct.wake_direct_writer(true,false){w=true;}
    w
   });
   if let Some(w)=matched{
    if w{woken=true;}
   }else if ev.readable{
    if let Some(listener)=self.poll_table.get_listener(ev.handle){
     if listener.wake_direct_acceptor(true,false){
      woken=true;
     }
    }
   }
  }
  woken
 }
}
impl cel_scheduler::IdlePollHook for DirectIdlePoll{
 fn poll_home_nonblocking(&self,worker_index:usize)->bool{
  let mut woken=false;
  let mut events=[std::mem::MaybeUninit::<sockets::DirectPollEvent>::uninit();256];
  let n=self.direct_poller.poll_home_nonblocking_events_uninit(worker_index,&mut events);
  if n>0&&self.wake_ready_events(&events,n){woken=true;}
  if self.protocols.has_inline_tokio()&&self.protocols.poll_tokio_home_throttled(worker_index){woken=true;}
  woken
 }
 fn poll_nonblocking(&self,worker_index:usize)->bool{
  let mut events=[std::mem::MaybeUninit::<sockets::DirectPollEvent>::uninit();256];
  let n=self.direct_poller.poll_nonblocking_events_uninit(worker_index,&mut events);
  if n==0{return false;}
  self.wake_ready_events(&events,n)
 }
 fn poll_blocking(&self,worker_index:usize,timeout_ms:i32,should_park:&dyn Fn()->bool)->Option<bool>{
  let tokio_active=self.protocols.has_inline_tokio();
  let direct_timeout=if tokio_active{timeout_ms.min(1)}else{timeout_ms};
  let mut events=[std::mem::MaybeUninit::<sockets::DirectPollEvent>::uninit();256];
  if let Some(n)=self.direct_poller.poll_blocking_events_uninit(worker_index,&mut events,direct_timeout,should_park){
   let mut woken=n>0&&self.wake_ready_events(&events,n);
   if !woken&&tokio_active&&self.protocols.poll_tokio_nonblocking(worker_index){woken=true;}
   return Some(woken);
  }
  if tokio_active{
   return self.protocols.poll_tokio_blocking(worker_index,timeout_ms,should_park);
  }
  None
 }
 fn wake(&self){
  self.direct_poller.wake();
  self.protocols.wake_tokio_all();
 }
 fn wake_worker(&self,worker_index:usize){
  self.direct_poller.wake_worker(worker_index);
  self.protocols.wake_tokio_worker(worker_index);
 }
}
pub(crate) struct Driver{handle:Handle,threads:Vec<JoinHandle<()>>,idle_poll:Arc<dyn cel_scheduler::IdlePollHook>}
impl Driver{
 pub(crate) fn start(mut config:Config,process:crate::process::Context,workers:usize)->io::Result<Self>{
  if config.max_bytes==0||config.max_bytes>sockets::MAX_BYTES{
   return Err(input("invalid standard I/O capacities"));
  }
  if config.file_workers==0{
   config.file_workers=workers.max(1);
  }
  config.root=config.root.canonicalize()?;
  if !config.root.is_dir(){return Err(input("standard I/O root must be a directory"));}
  let shard_count=reactor_shards_for_workers(workers);
  let slots=sockets::SocketSlots::unbounded();
  let direct_poller=Arc::new(sockets::DirectPoller::with_shards(shard_count)?);
  let mut reactors=Vec::with_capacity(shard_count);
  let mut receivers=Vec::with_capacity(shard_count);
  let mut query_receivers=Vec::with_capacity(shard_count);
  let mut shard_handles=Vec::with_capacity(shard_count);
  for shard_idx in 0..shard_count{
   let allocator=sockets::HandleAllocator::new(shard_idx as u16);
   let mut reactor=sockets::Reactor::unbounded()?
    .with_shared_slots(slots.clone())
    .with_max_queued_writes(config.max_queued_writes)
    .with_handle_allocator(shard_idx as u16,Arc::clone(&allocator))
    .with_direct_poller(Arc::clone(&direct_poller));
   if shard_count>1{
    reactor=reactor.with_deferred_accept(true);
   }
   let waker=reactor.waker();
   let (sender,receiver)=tokio::sync::mpsc::unbounded_channel();
   let (observer,queries)=mpsc::sync_channel(4);
   shard_handles.push(ShardHandle{
    sender,observer,waker,io_sleeping:AtomicBool::new(false),
    abandoned:Mutex::new(vec![]),has_retiring:AtomicBool::new(false),retiring:Mutex::new(vec![]),
    allocator,has_scoped_direct:AtomicBool::new(false),scoped_direct:Mutex::new(ScopedDirectTable::default()),direct_only_sockets:AtomicUsize::new(0),sockets:AtomicUsize::new(0),
   });
   reactors.push(reactor);
   receivers.push(receiver);
   query_receivers.push(queries);
  }
  let protocols=Arc::new(protocols::ProtocolHub::new(slots.clone(),Arc::clone(&direct_poller),workers));
  let shared=Arc::new(Shared{stores:Default::default(),file_pool:std::sync::OnceLock::new(),root_dir:std::sync::OnceLock::new(),files:filesystem::Files::for_workers(workers),shards:shard_handles.into_boxed_slice(),protocols,next_shard:AtomicUsize::new(0),next_accept_shard:AtomicUsize::new(0),closed:AtomicBool::new(false),
   budget:Budget::new(workers),slots,direct_poller:Arc::clone(&direct_poller),direct_sockets:Arc::new(DirectSocketTable::new(shard_count)),config,process,submitted:AtomicU64::new(0),delivered:AtomicU64::new(0),discarded:AtomicU64::new(0),has_retiring_budget:AtomicBool::new(false),retiring_budget:Mutex::new(vec![])});
  let handle=Handle{shared:Arc::clone(&shared)};
  let mut threads=Vec::with_capacity(shard_count);
  for (shard_idx,((reactor,receiver),queries)) in reactors.into_iter().zip(receivers).zip(query_receivers).enumerate(){
   let state=Arc::clone(&shared);
   let shard_poller=Arc::clone(&direct_poller);
   let name=if shard_count==1{"cel-standard-io".to_string()}else{format!("cel-standard-io-{shard_idx}")};
   match thread::Builder::new().name(name).stack_size(cel_memory::topology::AUX_THREAD_STACK_BYTES).spawn(move||run(state,shard_idx,receiver,reactor,queries,shard_poller)){
    Ok(thread)=>threads.push(thread),
    Err(err)=>{
     handle.close();
     for thread in threads{let _=thread.join();}
     return Err(err);
    }
   }
  }
  let poll_table=Arc::clone(&shared.direct_sockets);
  let idle_poll:Arc<dyn cel_scheduler::IdlePollHook>=Arc::new(DirectIdlePoll{direct_poller,poll_table,protocols:Arc::clone(&shared.protocols)});
  Ok(Self{handle,threads,idle_poll})
 }
 pub(crate) fn handle(&self)->Handle{self.handle.clone()}
 pub(crate) fn attach_scheduler(&self,scheduler:cel_scheduler::SchedulerHandle){self.handle.shared.protocols.attach_scheduler(scheduler);}
 pub(crate) fn idle_poll_hook(&self)->std::sync::Weak<dyn cel_scheduler::IdlePollHook>{Arc::downgrade(&self.idle_poll)}
}
impl Drop for Driver{
 fn drop(&mut self){self.handle.close();self.handle.shared.protocols.shutdown();for thread in self.threads.drain(..){let _=thread.join();}let _=self.handle.shared.stores.close_all();}
}
mod filesystem;
mod store;
mod console;
fn admission(effect:&Effect,config:&Config)->Result<usize,Fault>{
 if builtins::protocol_signature(&effect.request().callee).is_some(){return protocols::admission(effect,config);}
 if effect.request().callee==ADOPT{return if effect.request().result_shape.is_none()&&effect.request().arguments.is_empty(){Ok(128)}else{Err(invalid("invalid scoped resource adoption"))};}
 if builtins::is_socket(&effect.request().callee)||effect.request().callee==TRANSFER{return socket_admission(effect,config);}
 if effect.request().callee==builtins::DNS_RESOLVE{
  if effect.request().result_shape.as_deref()!=Some(&ValueShape::Result(Box::new(ValueShape::Vector(Box::new(ValueShape::HeapText))),Box::new(ValueShape::HeapText))){return Err(invalid("DNS reply signature mismatch"));}
  return match effect.request().arguments.as_slice(){[Value::Text(host),Value::U64(port)]if !host.is_empty()&&host.len()<=253&&host.is_ascii()&&!host.bytes().any(|byte|byte.is_ascii_control()||byte==b' '||byte==b'\0')&&*port>0&&*port<=65535=>Ok(host.len()+4096),_=>Err(invalid("DNS requires host up to 253 ASCII bytes and port 1..65535"))};
 }
 let request=effect.request();let text=ValueShape::HeapText;
 let output=match request.callee.as_str(){
  builtins::INPUT_LINE|builtins::INPUT_CHARS|builtins::OS_GETENV=>ValueShape::Option(Box::new(text.clone())),
  builtins::STORE_OPEN|builtins::STORE_APPEND|builtins::FILE_OPEN|builtins::FILE_WRITE|builtins::FILE_POSITION=>ValueShape::U64,
  builtins::STORE_GET|builtins::STORE_READ|builtins::FILE_READ|builtins::FILE_READ_LINE=>ValueShape::Option(Box::new(ValueShape::Binary)),
  builtins::STORE_CLOSE|builtins::STORE_SYNC|builtins::STORE_REMOVE|builtins::STORE_PUT|builtins::WRITE_STDERR|builtins::FILE_SYNC|builtins::FILE_CLOSE=>ValueShape::Bool,
  builtins::FS_WILDCARD|builtins::FS_LIST_DIR=>ValueShape::Vector(Box::new(text.clone())),
  builtins::FS_READ_FILE_INFO=>ValueShape::tuple([text.clone(),ValueShape::U64]),
  builtins::FS_MAKE_DIR|builtins::FS_DEL_DIR|builtins::FS_DELETE|builtins::FS_RENAME|
  builtins::FS_ENSURE_DIR|builtins::FS_IS_REGULAR|builtins::FS_IS_DIR=>ValueShape::Bool,
  builtins::STRONG_RAND_BYTES|builtins::FS_READ|builtins::FS_READ_RANGE|builtins::TCP_EXCHANGE=>ValueShape::Binary,
  builtins::FS_ABSNAME|builtins::FS_READ_TEXT=>text.clone(),builtins::FS_WRITE|builtins::FS_WRITE_TEXT|builtins::FS_APPEND|builtins::FS_APPEND_TEXT|builtins::FS_SIZE=>ValueShape::U64,
  _=>return Err(invalid("unknown standard I/O function")),
 };
 if request.result_shape.as_deref()!=Some(&ValueShape::Result(Box::new(output),Box::new(text))){return Err(invalid("standard I/O reply signature mismatch"));}
 let (path,payload,limit)=match (request.callee.as_str(),request.arguments.as_slice()){
  (builtins::FS_READ|builtins::FS_READ_TEXT,[Value::Text(path),Value::U64(limit)])=>(path,0,Some(*limit)),
  (builtins::WRITE_STDERR,[Value::Text(s)]) if s.len()<=config.max_bytes => return Ok(s.len()+128),
  (builtins::INPUT_LINE,[]) => return Ok(config.max_bytes),
  (builtins::INPUT_CHARS,[Value::U64(n)]) if *n <= config.max_bytes as u64 => return Ok(config.max_bytes),
  (builtins::OS_GETENV,[Value::Text(key)]) => return Ok(key.len()+128),
  (builtins::STORE_OPEN,[Value::Text(path),Value::Atom(_),Value::U64(_)])=>(path,0,None),
  (builtins::STORE_SYNC|builtins::STORE_CLOSE,[Value::U64(_)])=>return Ok(128),
  (builtins::STORE_READ,[Value::U64(_),Value::U64(_)])=>return Ok(config.max_bytes+128),
  (builtins::STORE_GET|builtins::STORE_APPEND|builtins::STORE_REMOVE,[Value::U64(_),Value::Bytes(b)]) if b.len()<=config.max_bytes => return Ok(b.len()+config.max_bytes+128),
  (builtins::STORE_PUT,[Value::U64(_),Value::Bytes(k),Value::Bytes(v)]) if k.len().saturating_add(v.len())<=config.max_bytes => return Ok(k.len()+v.len()+128),
  (builtins::FILE_OPEN,[Value::Text(path),Value::Atom(_)])=>(path,0,None),
  (builtins::FILE_READ,[Value::U64(_),Value::U64(n)]) if *n <= config.max_bytes as u64 => return Ok(*n as usize+128),
  (builtins::FILE_WRITE,[Value::U64(_),Value::Bytes(b)]) if b.len()<=config.max_bytes => return Ok(b.len()+128),
  (builtins::FILE_POSITION,[Value::U64(_),Value::U64(_)]) |
  (builtins::FILE_CLOSE|builtins::FILE_SYNC,[Value::U64(_)]) => return Ok(128),
  (builtins::FILE_READ_LINE,[Value::U64(_)]) => return Ok(config.max_bytes),
  (builtins::STRONG_RAND_BYTES,[Value::U64(n)]) if *n <= config.max_bytes as u64 => return Ok(*n as usize + 128),
  (builtins::FS_RENAME,[Value::Text(path),Value::Text(dest)]) if !dest.contains('\0') => (path,dest.len(),None),
  (builtins::FS_WILDCARD|builtins::FS_ABSNAME|builtins::FS_LIST_DIR|builtins::FS_READ_FILE_INFO|builtins::FS_MAKE_DIR|builtins::FS_DEL_DIR|
   builtins::FS_DELETE|builtins::FS_ENSURE_DIR|builtins::FS_IS_REGULAR|builtins::FS_IS_DIR|builtins::FS_SIZE,[Value::Text(path)])=>(path,0,None),
  (builtins::FS_READ_RANGE,[Value::Text(path),Value::U64(_),Value::U64(limit)])=>(path,0,Some(*limit)),
  (builtins::FS_APPEND|builtins::FS_WRITE,[Value::Text(path),Value::Bytes(bytes)])=>(path,bytes.len(),None),
  (builtins::FS_APPEND_TEXT|builtins::FS_WRITE_TEXT,[Value::Text(path),Value::Text(text)])=>(path,text.len(),None),
  (builtins::TCP_EXCHANGE,[Value::Text(address),Value::Bytes(bytes),Value::U64(limit)])=>(address,bytes.len(),Some(*limit)),
  _=>return Err(invalid("standard I/O argument signature mismatch")),
 };
 if path.contains('\0')||payload>config.max_bytes||limit.is_some_and(|limit|limit==0||limit>config.max_bytes as u64){
  return Err(invalid("standard I/O path, payload or read limit exceeds configured bounds"));
 }
 let read_reservation=if request.callee==builtins::FS_READ_RANGE{limit.unwrap_or(0) as usize}else{0};
 Ok(path.len()+payload+read_reservation+128)
}
fn live(shared:&Shared,effect:&Effect)->bool{!shared.closed.load(Ordering::Acquire)&&effect.is_pending()}
fn shutdown_socket_result(callee:&str)->Result<Value,String>{
 if matches!(callee,builtins::TCP_RAW_SHUTDOWN|builtins::TCP_ACCEPT_SHUTDOWN|builtins::TCP_EXACT_SHUTDOWN){Err("service is shutting down".into())}else{Ok(Value::None)}
}
fn matches_socket_result_shape(callee:&str,shape:Option<&ValueShape>)->bool{
 let Some(ValueShape::Result(ok,err))=shape else{return false;};
 if err.as_ref()!=&ValueShape::HeapText{return false;}
 match callee{
  builtins::TCP_READ_FRAMES=>matches!(ok.as_ref(),ValueShape::Option(inner) if matches!(inner.as_ref(),ValueShape::Vector(elem) if elem.as_ref()==&ValueShape::Binary)),
  builtins::TCP_WRITE_FRAMES|builtins::TCP_WRITE|builtins::TCP_WRITE_VECTORED|builtins::TCP_WRITE_FRAME|builtins::TCP_WRITE_FRAME2|builtins::TCP_WRITE_LINE|builtins::TCP_LISTEN|builtins::TLS_LISTEN|builtins::TCP_CONNECT|builtins::TLS_CONNECT|builtins::TLS_CONNECT_CA|builtins::TCP_ACCEPT|builtins::TCP_ACCEPT_SHUTDOWN=>ok.as_ref()==&ValueShape::U64,
  builtins::TCP_READ|builtins::TCP_RAW_SHUTDOWN|builtins::TCP_READ_EXACT|builtins::TCP_EXACT_SHUTDOWN=>ok.as_ref()==&ValueShape::Binary,
  builtins::TCP_READ_FRAME|builtins::TCP_READ_FRAME2|builtins::TCP_READ_LINE|builtins::TCP_READ_UNTIL|builtins::TCP_FRAME_SHUTDOWN|builtins::TCP_FRAME2_SHUTDOWN|builtins::TCP_LINE_SHUTDOWN|builtins::TCP_UNTIL_SHUTDOWN=>matches!(ok.as_ref(),ValueShape::Option(inner) if inner.as_ref()==&ValueShape::Binary),
  builtins::TCP_CLOSE|builtins::TCP_ACTIVE|builtins::TCP_NODELAY|builtins::TCP_SET_NODELAY|TRANSFER=>ok.as_ref()==&ValueShape::Bool,
  builtins::TCP_LOCAL_ADDR|builtins::TCP_PEER_ADDR=>ok.as_ref()==&ValueShape::HeapText,
  _=>ok.as_ref()==&ValueShape::U64,
 }
}
fn socket_admission(effect:&Effect,config:&Config)->Result<usize,Fault>{
 let request=effect.request();
 if !matches_socket_result_shape(request.callee.as_str(),request.result_shape.as_deref()){return Err(invalid("socket reply signature mismatch"));}
 let bytes=match(request.callee.as_str(),request.arguments.as_slice()){
  (builtins::TCP_LISTEN|builtins::TCP_CONNECT,[Value::Text(address)])if address.len()<=128&&!address.contains('\0')=>address.len(),
  (builtins::TLS_LISTEN,[Value::Text(address),Value::Text(certificate),Value::Text(key)])if address.len()<=128&&!address.contains('\0')&&certificate.len()<=1024*1024&&key.len()<=1024*1024=>address.len()+certificate.len()+key.len(),
  (builtins::TLS_CONNECT,[Value::Text(address),Value::Text(name)])if address.len()<=128&&!address.contains('\0')&&name.len()<=253&&!name.contains('\0')=>address.len()+name.len(),
  (builtins::TLS_CONNECT_CA,[Value::Text(address),Value::Text(name),Value::Text(ca)])if address.len()<=128&&!address.contains('\0')&&name.len()<=253&&!name.contains('\0')&&ca.len()<=1024*1024=>address.len()+name.len()+ca.len(),
  (builtins::TCP_ACCEPT|builtins::TCP_ACCEPT_SHUTDOWN|builtins::TCP_CLOSE|builtins::TCP_LOCAL_ADDR|builtins::TCP_PEER_ADDR|builtins::TCP_NODELAY|TRANSFER,[Value::U64(_)])=>0,
  (builtins::TCP_READ|builtins::TCP_RAW_SHUTDOWN|builtins::TCP_READ_EXACT|builtins::TCP_EXACT_SHUTDOWN|builtins::TCP_READ_FRAME|builtins::TCP_READ_FRAME2|builtins::TCP_READ_LINE|builtins::TCP_FRAME_SHUTDOWN|builtins::TCP_FRAME2_SHUTDOWN|builtins::TCP_LINE_SHUTDOWN,[Value::U64(_),Value::U64(limit)])if *limit>0&&*limit<=config.max_bytes as u64=>*limit as usize,
  (builtins::TCP_READ_UNTIL|builtins::TCP_UNTIL_SHUTDOWN,[Value::U64(_),Value::Bytes(delimiter),Value::U64(limit)])if !delimiter.is_empty()&&delimiter.len()<=8&&*limit>0&&*limit<=config.max_bytes as u64=>*limit as usize,
  (builtins::TCP_ACTIVE,[Value::U64(_),Value::U64(_),Value::U64(_),Value::U64(packet),Value::U64(limit)]) if matches!(packet,0|1|2|4)&&*limit>0&&*limit<=config.max_bytes as u64=>0,
  (builtins::TCP_SET_NODELAY,[Value::U64(_),Value::Bool(_)])=>0,
  (builtins::TCP_WRITE|builtins::TCP_WRITE_FRAME|builtins::TCP_WRITE_LINE,[Value::U64(_),Value::Bytes(bytes)])if bytes.len()<=config.max_bytes=>bytes.len()+4,
  (builtins::TCP_READ_FRAMES,[Value::U64(_),Value::U64(limit),Value::U64(count)])
   if *limit>0&&*limit<=config.max_bytes as u64&&(1..=sockets::MAX_FRAMES as u64).contains(count)=>*limit as usize+*count as usize*4,
  (name @ (builtins::TCP_WRITE_VECTORED|builtins::TCP_WRITE_FRAMES),[Value::U64(_),Value::Vector{elements,..}])=>{
   const MAX_VECTORED_WRITE_CHUNKS: usize = 256;
   let framed=name==builtins::TCP_WRITE_FRAMES;
   if elements.len()>if framed{sockets::MAX_FRAMES}else{MAX_VECTORED_WRITE_CHUNKS}{return Err(invalid("too many socket write chunks"));}
   let mut total=0usize;
   for item in elements{
    let Value::Bytes(bytes)=item else{return Err(invalid("vectored write chunks must be Binary"))};
    total=total.saturating_add(bytes.len());
    if total>config.max_bytes{return Err(invalid("vectored write exceeds byte limit"));}
   }
   total+if framed{elements.len()*4}else{4}
  },
  (builtins::TCP_WRITE_FRAME2,[Value::U64(_),Value::Bytes(bytes)])if bytes.len()<=config.max_bytes=>bytes.len()+2,
  _=>return Err(invalid("invalid socket arguments or byte limits")),
 };Ok(bytes+128)
}
fn socket_request(effect:&mut Effect)->io::Result<sockets::Request>{
 let name=effect.request().callee.clone();let mut args=effect.take_arguments().into_iter();
 if name==builtins::TLS_LISTEN{
  let(Some(Value::Text(address)),Some(Value::Text(certificate)),Some(Value::Text(key)))=(args.next(),args.next(),args.next()) else{return Err(input("TLS listener needs address, certificate and key"))};
  let address=address.parse::<SocketAddr>().map_err(|_|input("TLS listener address must be numeric IP:port"))?;
  return Ok(sockets::Request::TlsListen(address,certificate,key));
 }
 if matches!(name.as_str(),builtins::TLS_CONNECT|builtins::TLS_CONNECT_CA){
  let(Some(Value::Text(address)),Some(Value::Text(server_name)))=(args.next(),args.next())else{return Err(input("TLS client needs address and server name"))};
  let address=address.parse::<SocketAddr>().map_err(|_|input("TLS client address must be numeric IP:port"))?;
  let ca=if name==builtins::TLS_CONNECT_CA{let Some(Value::Text(ca))=args.next()else{return Err(input("TLS client trust anchor missing"))};Some(ca)}else{None};
  return Ok(sockets::Request::TlsConnect(address,server_name,ca));
 }
 if matches!(name.as_str(),builtins::TCP_LISTEN|builtins::TCP_CONNECT){
  let Some(Value::Text(address))=args.next()else{return Err(input("socket address missing"))};
  let address=address.parse::<SocketAddr>().map_err(|_|input("socket address must be numeric IP:port"))?;
  return Ok(if name==builtins::TCP_LISTEN{sockets::Request::Listen(address)}else{sockets::Request::Connect(address)});
 }
 let Some(Value::U64(handle))=args.next()else{return Err(input("socket handle missing"))};
 Ok(match name.as_str(){
  builtins::TCP_ACCEPT|builtins::TCP_ACCEPT_SHUTDOWN=>sockets::Request::Accept(handle),builtins::TCP_CLOSE=>sockets::Request::Close(handle),
  builtins::TCP_NODELAY=>sockets::Request::NoDelay(handle),
  builtins::TCP_SET_NODELAY=>{let Some(Value::Bool(enabled))=args.next() else{return Err(input("missing TCP_NODELAY value"))};sockets::Request::SetNoDelay(handle,enabled)},
  builtins::TCP_LOCAL_ADDR=>sockets::Request::LocalAddr(handle),builtins::TCP_PEER_ADDR=>sockets::Request::PeerAddr(handle),
  builtins::TCP_READ|builtins::TCP_RAW_SHUTDOWN|builtins::TCP_READ_EXACT|builtins::TCP_EXACT_SHUTDOWN=>{let Some(Value::U64(limit))=args.next()else{return Err(input("socket read limit missing"))};if matches!(name.as_str(),builtins::TCP_READ|builtins::TCP_RAW_SHUTDOWN){sockets::Request::Read(handle,limit as usize)}else{sockets::Request::ReadExact(handle,limit as usize)}},
  builtins::TCP_READ_FRAME|builtins::TCP_READ_LINE|builtins::TCP_FRAME_SHUTDOWN|builtins::TCP_LINE_SHUTDOWN=>{let Some(Value::U64(limit))=args.next()else{return Err(input("frame read limit missing"))};if matches!(name.as_str(),builtins::TCP_READ_FRAME|builtins::TCP_FRAME_SHUTDOWN){sockets::Request::ReadFrame(handle,limit as usize)}else{sockets::Request::ReadLine(handle,limit as usize)}},
  builtins::TCP_READ_FRAME2|builtins::TCP_FRAME2_SHUTDOWN=>{
   let Some(Value::U64(limit))=args.next()else{return Err(input("frame read limit missing"));};
   sockets::Request::ReadFrame2(handle,limit as usize)
  },
  builtins::TCP_READ_UNTIL|builtins::TCP_UNTIL_SHUTDOWN=>{let Some(Value::Bytes(delimiter))=args.next()else{return Err(input("socket read delimiter missing"))};let Some(Value::U64(limit))=args.next()else{return Err(input("socket read limit missing"))};sockets::Request::ReadUntil(handle,limit as usize,delimiter.into_vec())},
  builtins::TCP_WRITE=>{
   if let Some(partial)=effect.take_partial_write(){
    return Ok(sockets::Request::WritePartial(handle,partial));
   }
   let Some(Value::Bytes(bytes))=args.next()else{return Err(input("socket write bytes missing"))};
   sockets::Request::Write(handle,bytes.into_vec())
  },
  builtins::TCP_READ_FRAMES=>{
   let (Some(Value::U64(limit)),Some(Value::U64(count)))=(args.next(),args.next())else{return Err(input("missing Packet4 batch read limits"));};
   sockets::Request::ReadFrames(handle,limit as usize,count as usize)
  },
  builtins::TCP_WRITE_FRAMES=>{
   if let Some(partial)=effect.take_partial_write(){
    return Ok(sockets::Request::WritePartial(handle,partial));
   }
   let Some(Value::Vector{elements,..})=args.next()else{return Err(input("socket vectored write chunks missing"))};
   let mut chunks=Vec::with_capacity(elements.len());
   for item in elements{
    let Value::Bytes(bytes)=item else{return Err(input("vectored write chunk must be Binary"))};
    chunks.push(Arc::clone(bytes.as_arc()));
   }
   sockets::Request::WriteFrames(handle,chunks)
  },
  builtins::TCP_WRITE_VECTORED=>{
   let Some(Value::Vector{elements,..})=args.next()else{return Err(input("socket vectored write chunks missing"))};
   let mut chunks=Vec::with_capacity(elements.len());
   for item in elements{
    let Value::Bytes(bytes)=item else{return Err(input("vectored write chunk must be Binary"))};
    chunks.push(bytes.into_vec());
   }
   sockets::Request::WriteVectored(handle,chunks)
  },
  builtins::TCP_WRITE_FRAME|builtins::TCP_WRITE_LINE=>{let Some(Value::Bytes(bytes))=args.next()else{return Err(input("frame write bytes missing"))};if name==builtins::TCP_WRITE_FRAME{sockets::Request::WriteFrame(handle,bytes.into_vec())}else{sockets::Request::WriteLine(handle,bytes.into_vec())}},
  builtins::TCP_WRITE_FRAME2=>{
   let Some(Value::Bytes(bytes))=args.next()else{return Err(input("frame write bytes missing"));};
   sockets::Request::WriteFrame2(handle,bytes.into_vec())
  },
  _=>return Err(input("unknown socket operation")),
 })
}
#[derive(Clone)]
struct SocketOwner{actor:Weak<ScheduledActor>,actor_id:u64,scope:Option<(Weak<crate::owned_async::SharedBudget>,Option<Instant>)>}
impl SocketOwner{
 fn for_effect(effect:&Effect,actor:Weak<ScheduledActor>)->Self{
  let options=effect.execution_options();
  let actor_id=actor.upgrade().map_or(0,|actor|actor.id());
  Self{actor,actor_id,scope:options.shared.filter(|budget|budget.is_request()).map(|budget|(Arc::downgrade(&budget),options.deadline))}
 }
 fn for_options(options:Option<crate::owned_async::Options>,actor:&Arc<ScheduledActor>)->Self{
  let scope=options.and_then(|o|o.shared.filter(|b|b.is_request()).map(|b|(Arc::downgrade(&b),o.deadline)));
  Self{actor:Arc::downgrade(actor),actor_id:actor.id(),scope}
 }
 fn expired(&self)->bool{
  self.actor.upgrade().is_none_or(|actor|actor.is_closed())||self.scope.as_ref().is_some_and(|(budget,deadline)|budget.upgrade().is_none_or(|budget|budget.failure().is_some())||deadline.is_some_and(|at|Instant::now()>=at))
 }
}
/// O(1) reverse-indexed ownership table eliminating O(N) full-table scans on
/// actor retirement, ADOPT, and 2ms housekeeping ticks.
#[derive(Default)]
struct OwnerIndex{
 map:BTreeMap<u64,SocketOwner>,
 by_actor:HashMap<u64,Vec<u64>,std::hash::BuildHasherDefault<FastU64Hasher>>,
 scoped:std::collections::HashSet<u64,std::hash::BuildHasherDefault<FastU64Hasher>>,
}
impl OwnerIndex{
 fn insert(&mut self,handle:u64,owner:SocketOwner){
  let new_actor=owner.actor_id;
  let has_scope=owner.scope.is_some();
  if let Some(prev)=self.map.insert(handle,owner){
   if prev.actor_id!=new_actor&&prev.actor_id!=0{
    if let Some(list)=self.by_actor.get_mut(&prev.actor_id){
     if let Some(pos)=list.iter().position(|&h|h==handle){list.swap_remove(pos);}
     if list.is_empty(){self.by_actor.remove(&prev.actor_id);}
    }
   }
  }
  if new_actor!=0{
   let list=self.by_actor.entry(new_actor).or_default();
   if !list.contains(&handle){list.push(handle);}
  }
  if has_scope{self.scoped.insert(handle);}else{self.scoped.remove(&handle);}
 }
 fn remove(&mut self,handle:u64)->Option<SocketOwner>{
  let prev=self.map.remove(&handle)?;
  self.scoped.remove(&handle);
  if prev.actor_id!=0{
   if let Some(list)=self.by_actor.get_mut(&prev.actor_id){
    if let Some(pos)=list.iter().position(|&h|h==handle){list.swap_remove(pos);}
    if list.is_empty(){self.by_actor.remove(&prev.actor_id);}
   }
  }
  Some(prev)
 }
 fn take_actor_handles(&mut self,actor_id:u64)->Vec<u64>{
  if actor_id==0{return Vec::new();}
  self.by_actor.remove(&actor_id).unwrap_or_default()
 }
 fn get(&self,handle:&u64)->Option<&SocketOwner>{self.map.get(handle)}
 fn map(&self)->&BTreeMap<u64,SocketOwner>{&self.map}
 fn keys(&self)->std::collections::btree_map::Keys<'_,u64,SocketOwner>{self.map.keys()}
 fn range<R:std::ops::RangeBounds<u64>>(&self,r:R)->std::collections::btree_map::Range<'_,u64,SocketOwner>{self.map.range(r)}
}
fn socket_completion(job:Job,result:io::Result<sockets::Value>,sockets:&mut sockets::Reactor,replies:&mut VecDeque<Completed>,owners:&mut OwnerIndex,shared:&Shared){
 let result=match result{
  Ok(sockets::Value::Frames(frames)) if job.effect.request().callee==builtins::TCP_READ_FRAMES=>{
   packet4_completion(job,Packet4Reply::Frames(frames),replies,true);return;
  },
  Ok(sockets::Value::Bytes(bytes))=>{
   packet4_completion(job,Packet4Reply::Bytes(bytes),replies,false);return;
  },
  Ok(sockets::Value::Count(count))=>{
   let is_p4=job.effect.request().callee==builtins::TCP_WRITE_FRAMES;
   packet4_completion(job,Packet4Reply::Written(count),replies,is_p4);return;
  },
  result=>result,
 };
 let mut created=None;let result=result.map(|value|match value{
  sockets::Value::Handle(handle)=>{created=Some((handle,SocketOwner::for_effect(&job.effect,job.effect.socket_owner())));Value::U64(handle)},sockets::Value::Count(count)=>Value::U64(count),
  sockets::Value::Closed(flag)|sockets::Value::OptionValue(flag)=>Value::Bool(flag),sockets::Value::Address(address)=>Value::Text(address),sockets::Value::Bytes(bytes)=>Value::Bytes(bytes.into()),
  sockets::Value::Frame(bytes)=>bytes.map(|bytes|Value::Some(Box::new(Value::Bytes(bytes.into())))).unwrap_or(Value::None),
  sockets::Value::Frames(frames)=>frames.map(|frames|{
   let capacity=frames.len();let elements=frames.into_iter().map(|frame|Value::Bytes(frame.into())).collect();
   Value::Some(Box::new(Value::Vector{capacity,elements}))
  }).unwrap_or(Value::None),
 }).map_err(|error|error.to_string());
 if let Some(mut completed)=complete(job,result){
  if let Some((handle,owner))=created{
   if let Some(direct)=sockets.direct_tcp(handle){
    direct.set_owner(owner.actor_id);
    shared.direct_sockets.insert(handle,direct);
   }else if let Some(listener)=sockets.direct_listener(handle){
    shared.direct_sockets.insert_listener(handle,listener);
   }
   owners.insert(handle,owner);completed.socket=Some(handle);
  }
  replies.push_back(completed);
 }else if let Some((handle,_))=created{sockets.close(handle);}
}
fn packet4_completion(job:Job,result:Packet4Reply,replies:&mut VecDeque<Completed>,is_p4:bool){
 let Job{effect,permit,socket_handle,..}=job;
 if is_p4{if permit.shared.closed.load(Ordering::Acquire){effect.cancel_wait();return;}}
 else if !live(&permit.shared,&effect){effect.cancel_wait();return;}
 let reply=match effect.packet4_result(result){
  Ok(reply)=>reply,
  Err((fault,effect))=>{effect.fail(fault);return;},
 };
 let shared=Arc::clone(&permit.shared);
 let completed=Completed{opened:None,protocol:None,reply:Some(reply),_permit:permit,socket:None,resource:socket_handle,adopted:vec![]};
 // Established sockets need no publication of a new handle. Retire the
 // effect on this poll turn when there are no older completion receipts.
 if !replies.is_empty(){replies.push_back(completed);}
 else if let Some(deferred)=completed.try_publish(&shared){replies.push_back(deferred);}
}
fn complete(job:Job,result:Result<Value,String>)->Option<Completed>{
 let Job{effect,permit,socket_handle,..}=job;
 if !live(&permit.shared,&effect){effect.cancel_wait();return None;}
 if effect.request().callee!=ADOPT{
  if let (Ok(val),Some(ValueShape::Result(ok_shape,err_shape)))=(&result,effect.request().result_shape.as_deref()){
   if err_shape.as_ref()==&ValueShape::HeapText{
    let direct_kind=match (ok_shape.as_ref(),val){
     (ValueShape::U64,Value::U64(_))=>1u8,
     (ValueShape::Bool,Value::Bool(_))=>2u8,
     (ValueShape::Binary,Value::Bytes(_))=>3u8,
     (ValueShape::HeapText,Value::Text(_))=>4u8,
     (ValueShape::Vector(el),Value::Vector{elements,..}) if el.as_ref()==&ValueShape::Binary&&elements.iter().all(|v|matches!(v,Value::Bytes(_)))=>5u8,
     _=>0u8,
    };
    if direct_kind!=0{
     let Ok(val)=result else{unreachable!()};
     let direct=match (direct_kind,val){
      (1,Value::U64(n))=>Packet4Reply::Written(n),
      (2,Value::Bool(b))=>Packet4Reply::Bool(b),
      (3,Value::Bytes(b))=>Packet4Reply::SharedBytes(b),
      (4,Value::Text(t))=>Packet4Reply::Text(t),
      (5,Value::Vector{elements,..})=>Packet4Reply::ByteVec(elements.into_iter().map(|v|match v{Value::Bytes(b)=>b,_=>unreachable!()}).collect()),
      _=>unreachable!(),
     };
     return match effect.packet4_result(direct){
      Ok(reply)=>Some(Completed{opened:None,protocol:None,reply:Some(reply),_permit:permit,socket:None,resource:socket_handle,adopted:vec![]}),
      Err((_,effect))=>{effect.cancel_wait();None},
     };
    }
   }
  }
 }
 let value=if effect.request().callee==ADOPT{match result{Ok(_)=>None,Err(message)=>{effect.fail(invalid(message));return None;}}}else{Some(match result{Ok(value)=>Value::Ok(Box::new(value)),Err(error)=>Value::Err(Box::new(Value::Text(error.chars().take(1024).collect())))})};
 match effect.encode_result(value){
  Ok(reply)=>Some(Completed{opened:None,protocol:None,reply:Some(reply),_permit:permit,socket:None,resource:socket_handle,adopted:vec![]}),
  Err((_,effect,_))=>{effect.cancel_wait();None},
 }
}
fn materialize_direct_tcp(handle:u64,effect:&Effect,sockets:&mut sockets::Reactor,owners:&mut OwnerIndex,shard:&ShardHandle,shared:&Shared){
 if sockets.contains(handle){return;}
 let Some(direct)=shared.direct_sockets.get(handle) else{return;};
 if direct.is_materialized(){return;}
 let expected_owner=direct.owner_actor_id();
 let scoped_owner=if shard.has_scoped_direct.load(Ordering::Acquire){
  let mut scoped=lock(&shard.scoped_direct);
  let ow=scoped.remove(&handle);
  if scoped.is_empty(){shard.has_scoped_direct.store(false,Ordering::Release);}
  ow
 }else{None};
 let owner=if let Some(ow)=scoped_owner{
  ow
 }else{
  let caller_weak=effect.socket_owner();
  let Some(caller)=caller_weak.upgrade() else{return;};
  if caller.id()!=expected_owner{return;}
  SocketOwner::for_effect(effect,caller_weak)
 };
 if !direct.try_mark_materialized(){return;}
 shard.direct_only_sockets.fetch_sub(1,Ordering::Relaxed);
 if sockets.adopt_direct_stream(handle,direct).is_ok(){
  owners.insert(handle,owner);
  return;
 }
 let _=shared.direct_sockets.take(handle);
 shard.allocator.release(handle);
}
fn run(shared:Arc<Shared>,shard_idx:usize,mut receiver:tokio::sync::mpsc::UnboundedReceiver<ShardMsg>,mut sockets:sockets::Reactor,queries:Receiver<ObserverQuery>,direct_poller:Arc<sockets::DirectPoller>){
 let shard=&shared.shards[shard_idx];
 let mut pool:Option<EffectExecutor>=None;
 let mut dns:Option<EffectExecutor>=None;
 const BLOCKING_DRAIN_BATCH:usize=256;
 let (sender,completed)=mpsc::channel::<BlockingDone>();
 let mut replies=VecDeque::<Completed>::new();let mut network=BTreeMap::<u64,Job>::new();let mut persistent=BTreeMap::<u64,Job>::new();let mut next=1u64;
 let mut blocking_deadlines=std::collections::BTreeSet::<(Instant,u64)>::new();
 let mut network_deadlines=std::collections::BTreeSet::<(Instant,u64)>::new();
 let mut persistent_deadlines=std::collections::BTreeSet::<(Instant,u64)>::new();
 let mut expired_direct=Vec::<u64>::new();
 let mut active=active::Subscriptions::default();
 let mut owners=OwnerIndex::default();
 let mut blocking=HashMap::<u64,Blocking>::new();
 let mut pending_adopts=Vec::<PendingAdopt>::new();
 let mut prefetched:Option<ShardMsg>=None;
 let mut did_socket_work=false;
 let mut last_housekeeping=Instant::now();
 let mut cancel_cursor_net=0u64;
 let mut cancel_cursor_pers=0u64;
 while !shared.closed.load(Ordering::Acquire){
  let hot_turn=!shared.process.requested()&&blocking.is_empty()&&network.is_empty()&&pending_adopts.is_empty()&&(shard_idx!=0||!shared.protocols.has_deferred())&&last_housekeeping.elapsed()<Duration::from_millis(2);
  if !hot_turn{
   last_housekeeping=Instant::now();
   if let Ok(q)=queries.try_recv(){
    if !q.reply.is_closed(){
     use std::ops::Bound::{Excluded,Unbounded};
     let page=if q.ports{shared.protocols.observer_page(q.after,q.limit)}else{
      {
       let mut items:Vec<ObserverResource>=owners.range((q.after.map_or(Unbounded,Excluded),Unbounded)).take(q.limit).filter_map(|(&id,o)|Some(ObserverResource::Socket{id,owner:o.actor_id,socket:sockets.observer_socket(id)?})).collect();
       shared.direct_sockets.collect_observer_sockets(shard_idx,q.after,q.limit,&mut items);
       items.sort_by_key(|res|match res{ObserverResource::Socket{id,..}|ObserverResource::Port{id,..}=>*id});
       items.truncate(q.limit);
       Some(items)
      }
     };
     let _=q.reply.send(page);
    }
   }
   for handle in std::mem::take(&mut *lock(&shard.abandoned)){
    let closed_reactor=sockets.close(handle);owners.remove(handle);shared.direct_sockets.remove_listener(handle);
    if let Some(direct)=shared.direct_sockets.take(handle){
     if !closed_reactor&&!direct.is_materialized(){
      direct.close_now();
      shard.direct_only_sockets.fetch_sub(1,Ordering::Relaxed);
      shard.allocator.release(handle);
     }
    }
    if shard.has_scoped_direct.load(Ordering::Acquire){
     let mut scoped=lock(&shard.scoped_direct);
     scoped.remove(&handle);
     if scoped.is_empty(){shard.has_scoped_direct.store(false,Ordering::Release);}
    }
   }
   let now = Instant::now();
   expired_direct.clear();
   direct_poller.drain_expired_deadlines(shard_idx, now, &mut expired_direct);
   for &handle in &expired_direct{
    if (handle&(1u64<<63))!=0{
     shared.protocols.expire_direct_protocol(handle,now);
     continue;
    }
    if let Some(direct)=shared.direct_sockets.get(handle){direct.expire_direct_io(now);}
    else if let Some(listener)=shared.direct_sockets.get_listener(handle){listener.expire_direct_accept(now);}
   }
   if !owners.scoped.is_empty(){
    let retired=owners.scoped.iter().copied().filter(|&handle|{
     !sockets.contains(handle)||owners.get(&handle).is_none_or(SocketOwner::expired)
    }).collect::<Vec<_>>();
    for handle in retired{
     active.check_scope(handle,now,true);
     sockets.close(handle);
     owners.remove(handle);
     shared.direct_sockets.remove(handle);
     shared.direct_sockets.remove_listener(handle);
    }
   }
   if shard.has_scoped_direct.load(Ordering::Acquire){
    let mut scoped=lock(&shard.scoped_direct);
    let retired:Vec<u64>=scoped.iter().filter(|(_,ow)|ow.expired()).map(|(&h,_)|h).collect();
    for handle in retired{
     scoped.remove(&handle);
     if let Some(direct)=shared.direct_sockets.take(handle){
      if !direct.is_materialized(){
       direct.close_now();
       shard.direct_only_sockets.fetch_sub(1,Ordering::Relaxed);
       shard.allocator.release(handle);
      }
     }
    }
    if scoped.is_empty(){shard.has_scoped_direct.store(false,Ordering::Release);}
   }
   active.check_all_scopes(now);
   if shard_idx==0{shared.protocols.sweep_expired_scoped();}
  }
  let mut submitted_socket=false;
  for _ in 0..128{
   let Some(msg)=prefetched.take().or_else(||receiver.try_recv().ok()) else{break;};
   let mut job=match msg{
    ShardMsg::Job(job)=>job,
    ShardMsg::AdoptAccepted{job,stream}=>{
     if !live(&shared,&job.effect){job.effect.cancel_wait();drop(stream);continue;}
     let result=sockets.register_accepted(stream).map(sockets::Value::Handle);
     socket_completion(job,result,&mut sockets,&mut replies,&mut owners,&shared);
     did_socket_work=true;
     shard.sockets.store(sockets.resources(),Ordering::Release);
     continue;
    },
    ShardMsg::AdoptScoped{source_actor,target_owner,reply}=>{
     let handles=owners.take_actor_handles(source_actor.id());
     for &handle in &handles{
      if let Some(direct)=sockets.direct_tcp(handle){direct.set_owner(target_owner.actor_id);direct.fence();}
      owners.insert(handle,target_owner.clone());
     }
     let _=reply.send(handles);
     let _=shared.shards[0].waker.wake();
     continue;
    },
   };
   let is_p4=matches!(job.effect.request().callee.as_str(),builtins::TCP_READ_FRAMES|builtins::TCP_WRITE_FRAMES);
   if is_p4{
    if shared.closed.load(Ordering::Acquire){job.effect.cancel_wait();continue;}
   }else if !live(&shared,&job.effect){job.effect.cancel_wait();continue;}
   if !job.unbounded_accept&&job.deadline<=Instant::now(){
    if job.effect.submission_started()||job.effect.begin_submission(){if let Some(reply)=complete(job,Err("operation timed out".into())){replies.push_back(reply);}}
    continue;
   }
   if builtins::protocol_signature(&job.effect.request().callee).is_some(){
    shared.protocols.submit(job);
   }else if job.effect.request().callee==ADOPT{
    let source=job.target.as_ref().and_then(Weak::upgrade);let target=job.effect.socket_owner();
    let target_owner=SocketOwner::for_effect(&job.effect,target);
    let mut handles=source.as_ref().map_or_else(Vec::new,|src|owners.take_actor_handles(src.id()));
    for &handle in &handles{
     if let Some(direct)=sockets.direct_tcp(handle){direct.set_owner(target_owner.actor_id);direct.fence();}
     owners.insert(handle,target_owner.clone());
    }
    if let Some(src)=source.as_ref(){
     let target_actor=target_owner.actor.upgrade();
     for handle in src.take_owned_direct_sockets(){
      if let Some(direct)=shared.direct_sockets.get(handle){
       if !direct.is_materialized()&&direct.owner_actor_id()==src.id(){
        direct.set_owner(target_owner.actor_id);
        direct.fence();
        if let Some(ta)=target_actor.as_ref(){ta.add_owned_direct_socket(handle);}
        let h_shard=&shared.shards[shard_for_handle(&shared,handle)];
        if target_owner.scope.is_some()||h_shard.has_scoped_direct.load(Ordering::Acquire){
         let mut scoped=lock(&h_shard.scoped_direct);
         if target_owner.scope.is_some(){
          scoped.insert(handle,target_owner.clone());
          h_shard.has_scoped_direct.store(true,Ordering::Release);
         }else{
          scoped.remove(&handle);
          if scoped.is_empty(){h_shard.has_scoped_direct.store(false,Ordering::Release);}
         }
        }
        handles.push(handle);
       }
      }
     }
    }
    let protocol=source.as_ref().map(|actor|shared.protocols.adopt(actor.id(),target_owner.clone()));
    let mut remote_remaining=0usize;
    let mut remote_rx=None;
    if shared.shards.len()>1{
     if let Some(source_actor)=source.as_ref(){
      let (tx,rx)=mpsc::channel();
      for other in shared.shards.iter().skip(1){
       let sent=other.sender.send(ShardMsg::AdoptScoped{source_actor:Arc::clone(source_actor),target_owner:target_owner.clone(),reply:tx.clone()}).is_ok();
       if sent{
        remote_remaining+=1;
        let _=other.waker.wake();
       }
      }
      if remote_remaining>0{remote_rx=Some(rx);}
     }
    }
    if let Some(rx)=remote_rx{
     pending_adopts.push(PendingAdopt{job,handles,protocol,rx,remaining:remote_remaining});
    }else if let Some(mut reply)=complete(job,Ok(Value::Bool(true))){
     reply.adopted=handles;reply.protocol=protocol;replies.push_back(reply);
    }else{
     for handle in handles{sockets.close(handle);owners.remove(handle);shared.direct_sockets.remove(handle);}
    }
   }else if job.effect.request().callee==builtins::TCP_ACTIVE{
    if !job.effect.begin_submission(){continue;}
    if let Some(result)=active.try_configure_direct(&job.effect,&shared){
     if let Some(reply)=complete(job,result){replies.push_back(reply);}
    }else{
     if let Some(handle)=job.socket_handle{
      active.remove_direct(handle);
      materialize_direct_tcp(handle,&job.effect,&mut sockets,&mut owners,shard,&shared);
     }
     let result=active.configure(&job.effect,owners.map(),&mut sockets,&shared.config);
     if let Some(handle)=job.socket_handle{
      if let Some(direct)=sockets.direct_tcp(handle){direct.set_direct_enabled(!active.busy(handle));direct.fence();}
     }
     if let Some(reply)=complete(job,result){replies.push_back(reply);}
    }
   }else if job.effect.request().callee==TRANSFER{
    let handle=job.socket_handle.unwrap();
    let direct_transfer_res=if !sockets.contains(handle)&&!active.busy(handle)
     &&!persistent.values().any(|j|j.socket_handle==Some(handle))
     &&!replies.iter().any(|r|r.resource==Some(handle))
     &&job.effect.submission_started()
    {
     if let (Some(direct),Some(caller),Some(target))=(
      shared.direct_sockets.get(handle).filter(|d|!d.is_materialized()&&d.is_idle_for_transfer()),
      job.effect.socket_owner().upgrade(),
      job.target.as_ref().and_then(Weak::upgrade),
     ){
      if direct.owner_actor_id()!=caller.id(){
       Some(Err("only the current socket controller may transfer ownership".into()))
      }else if target.is_closed(){
       Some(Err("socket target Actor is closed".into()))
      }else{
       direct.set_owner(target.id());
       direct.fence();
       if target.id()!=caller.id(){
        caller.remove_owned_direct_socket(handle);
        target.add_owned_direct_socket(handle);
       }
       let new_scoped=SocketOwner::for_effect(&job.effect,Arc::downgrade(&target));
       if new_scoped.scope.is_some()||shard.has_scoped_direct.load(Ordering::Acquire){
        let mut scoped=lock(&shard.scoped_direct);
        if new_scoped.scope.is_some(){
         scoped.insert(handle,new_scoped);
         shard.has_scoped_direct.store(true,Ordering::Release);
        }else{
         scoped.remove(&handle);
         if scoped.is_empty(){shard.has_scoped_direct.store(false,Ordering::Release);}
        }
       }
       Some(Ok(Value::Bool(true)))
      }
     }else{None}
    }else{None};
    if let Some(result)=direct_transfer_res{
     let transferred=result.is_ok();
     if let Some(mut reply)=complete(job,result){
      if transferred{reply.socket=Some(handle);}
      replies.push_back(reply);
     }else if transferred{
      if let Some(direct)=shared.direct_sockets.take(handle){let _=direct.close_now();}
      shard.direct_only_sockets.fetch_sub(1,Ordering::Relaxed);
      shard.allocator.release(handle);
     }
     continue;
    }
    materialize_direct_tcp(handle,&job.effect,&mut sockets,&mut owners,shard,&shared);
    let controller=owners.get(&handle).and_then(|owner|owner.actor.upgrade());
    let caller=job.effect.socket_owner().upgrade();let target=job.target.as_ref().and_then(Weak::upgrade);
    let result=if !job.effect.submission_started(){Err("socket transfer was not admitted".into())}
     else if !sockets.contains(handle){Err("unknown or stale socket handle".into())}
     else if !controller.as_ref().zip(caller.as_ref()).is_some_and(|(owner,caller)|Arc::ptr_eq(owner,caller)){Err("only the current socket controller may transfer ownership".into())}
     else if target.as_ref().is_none_or(|target|target.is_closed()){Err("socket target Actor is closed".into())}
     else if active.busy(handle)||!sockets.is_idle(handle)||persistent.values().any(|job|job.socket_handle==Some(handle))||replies.iter().any(|reply|reply.resource==Some(handle)){Err("socket has pending operations or unpublished completions".into())}
     else{
      let new_owner=SocketOwner::for_effect(&job.effect,Arc::downgrade(target.as_ref().unwrap()));
      if let Some(direct)=sockets.direct_tcp(handle){direct.set_owner(new_owner.actor_id);direct.fence();}
      owners.insert(handle,new_owner);
      Ok(Value::Bool(true))
     };
    let transferred=result.is_ok();
    if let Some(mut reply)=complete(job,result){
     // Until acknowledgement publication, cancellation must not strand a
     // socket unknown to its new controller. Reuse creation's custody guard.
     if transferred{reply.socket=Some(handle);}replies.push_back(reply);
    }else if transferred{sockets.close(handle);owners.remove(handle);shared.direct_sockets.remove(handle);}
   }else if builtins::is_socket(&job.effect.request().callee){
    if !job.effect.begin_submission(){continue;}
    if let Some(handle)=job.socket_handle{
     materialize_direct_tcp(handle,&job.effect,&mut sockets,&mut owners,shard,&shared);
     if job.effect.request().callee==builtins::TCP_CLOSE{
      shared.direct_sockets.remove_listener(handle);
      shared.direct_sockets.remove(handle);
     }
    }
    if job.socket_handle.is_some_and(|h|active.busy(h))&&job.effect.request().callee.starts_with("std::net::tcp_read"){
     if let Some(reply)=complete(job,Err("passive read requires active mode to be disabled".into())){replies.push_back(reply);}continue;
    }
    if shared.process.requested()&&builtins::observes_shutdown(&job.effect.request().callee)&&
     (job.effect.request().callee==builtins::TCP_ACCEPT_SHUTDOWN||job.socket_handle.is_some_and(|handle|sockets.is_idle(handle))){
     if job.effect.request().callee!=builtins::TCP_ACCEPT_SHUTDOWN{if let Some(handle)=job.socket_handle{sockets.close(handle);}}
     let result=shutdown_socket_result(&job.effect.request().callee);
     if let Some(reply)=complete(job,result){replies.push_back(reply);}continue;
    }
    let id=next;let Some(after)=next.checked_add(1)else{job.effect.cancel_wait();continue};next=after;
    let result=socket_request(&mut job.effect).and_then(|request|if job.unbounded_accept{match request{sockets::Request::Accept(listener)=>sockets.accept_unbounded(id,listener),_=>Err(input("unbounded service operation must be accept"))}}else{sockets.submit(id,request,job.deadline)});
    match result{Ok(())=>{if !job.unbounded_accept{persistent_deadlines.insert((job.deadline,id));}persistent.insert(id,job);submitted_socket=true;},Err(error)=>{if let Some(reply)=complete(job,Err(error.to_string())){replies.push_back(reply);}}}
    shard.sockets.store(sockets.resources(),Ordering::Release);
   }else if job.effect.request().callee==builtins::TCP_EXCHANGE{
    if !job.effect.begin_submission(){continue;}
    let arguments=job.effect.take_arguments();
    let mut arguments=arguments.into_iter();
    let (Some(Value::Text(address)),Some(Value::Bytes(bytes)),Some(Value::U64(limit)))=(arguments.next(),arguments.next(),arguments.next()) else{
     job.effect.cancel_wait();continue;
    };
    let id=next;let Some(after)=next.checked_add(1) else{job.effect.cancel_wait();continue;};next=after;
    let result=address.parse::<SocketAddr>().map_err(|_|input("tcp_exchange needs a numeric IP:port address"))
     .and_then(|address|sockets.submit_exchange(id,address,bytes.into_vec(),limit as usize,job.deadline));
    match result{Ok(())=>{network_deadlines.insert((job.deadline,id));network.insert(id,job);},Err(error)=>{if let Some(reply)=complete(job,Err(error.to_string())){replies.push_back(reply);}}}
   }else if job.effect.request().callee==builtins::OS_GETENV{
    if !job.effect.begin_submission(){continue;}
    let result=match job.effect.take_arguments().into_iter().next(){
     Some(Value::Text(key))=>Ok(shared.config.environment.get(&key).map_or(Value::None,|v|Value::Some(Box::new(Value::Text(v.clone()))))),
     _=>Err("expected environment key".into()),
    };
    if let Some(reply)=complete(job,result){replies.push_back(reply);}
   }else{
    if !job.effect.begin_submission(){continue;}
    let id=next;let Some(after)=next.checked_add(1)else{job.effect.cancel_wait();continue;};next=after;
    let callee=job.effect.request().callee.clone();let arguments=job.effect.take_arguments();
    let deadline=job.deadline;let cancel=Arc::new(AtomicBool::new(false));let signal=Arc::clone(&cancel);
    let state=Arc::clone(&shared);let shard_waker=shared.shards[shard_idx].waker.clone();let completed=sender.clone();let permit=job.permit.clone();
    let selected=if callee==builtins::DNS_RESOLVE{
     if dns.is_none(){
      match EffectExecutor::unbounded(shared.config.file_workers){
       Ok(exec)=>dns=Some(exec),
       Err(error)=>{if let Some(reply)=complete(job,Err(error.into())){replies.push_back(reply);}continue;}
      }
     }
     dns.as_ref().unwrap().handle()
    }else{
     if pool.is_none(){
      match EffectExecutor::unbounded(shared.config.file_workers){
       Ok(exec)=>pool=Some(exec),
       Err(error)=>{if let Some(reply)=complete(job,Err(error.into())){replies.push_back(reply);}continue;}
      }
     }
     pool.as_ref().unwrap().handle()
    };
    blocking_deadlines.insert((job.deadline,id));blocking.insert(id,Blocking{job,cancel});
    let accepted=selected.try_submit(move||{
     let result=if signal.load(Ordering::Acquire)||state.closed.load(Ordering::Acquire)||Instant::now()>=deadline{Err("operation timed out or cancelled before execution".into())}
      else if callee==builtins::DNS_RESOLVE{resolve(arguments).map_err(|error|error.to_string())}
      else{file_operation(&state,&callee,arguments,&signal,deadline).map_err(|error|error.to_string())};
     let opened = match (callee.as_str(), &result) {
      (builtins::FILE_OPEN | builtins::STORE_OPEN, Ok(Value::U64(id))) => Some(filesystem::UnpublishedFile::new(state.clone(), *id, callee==builtins::STORE_OPEN)),
      _ => None,
     };
     let _=completed.send(BlockingDone{opened,id,result,_permit:permit});let _=shard_waker.wake();
    });
    if accepted.is_err(){if let Some(entry)=blocking.remove(&id){if let Some(reply)=complete(entry.job,Err("blocking I/O queue is full".into())){replies.push_back(reply);}}}
   }
  }
  if submitted_socket{
   let immediate=sockets.service_dirty();
   if !immediate.is_empty(){
    did_socket_work=true;
    for result in immediate{if active.has_read(result.id){active.complete(result.id,result.result);}else if let Some(job)=persistent.remove(&result.id){socket_completion(job,result.result,&mut sockets,&mut replies,&mut owners,&shared);}}
   }
  }
  if !pending_adopts.is_empty(){
   let mut i=0;
   while i<pending_adopts.len(){
    let mut disconnected=false;
    loop{
     match pending_adopts[i].rx.try_recv(){
      Ok(remote_handles)=>{
       pending_adopts[i].handles.extend(remote_handles);
       pending_adopts[i].remaining=pending_adopts[i].remaining.saturating_sub(1);
       if pending_adopts[i].remaining==0{break;}
      },
      Err(mpsc::TryRecvError::Empty)=>break,
      Err(mpsc::TryRecvError::Disconnected)=>{disconnected=true;break;},
     }
    }
    if pending_adopts[i].remaining==0||disconnected{
     let adopt=pending_adopts.swap_remove(i);
     if let Some(mut reply)=complete(adopt.job,Ok(Value::Bool(true))){
      reply.adopted=adopt.handles;reply.protocol=adopt.protocol;replies.push_back(reply);
     }else{
      for handle in adopt.handles{
       let target_shard=shard_for_handle(&shared,handle);
       if target_shard==shard_idx{
        sockets.close(handle);owners.remove(handle);shared.direct_sockets.remove(handle);
       }else{
        let s=&shared.shards[target_shard];
        lock(&s.abandoned).push(handle);
        let _=s.waker.wake();
       }
      }
     }
    }else{
     i+=1;
    }
   }
  }
  for _ in 0..BLOCKING_DRAIN_BATCH{match completed.try_recv(){
   Ok(mut done)=>if let Some(entry)=blocking.remove(&done.id){blocking_deadlines.remove(&(entry.job.deadline,done.id));
    let result=if Instant::now()>=entry.job.deadline{drop(done.opened.take());Err("operation timed out".into())}else{done.result};
    if let Some(mut reply)=complete(entry.job,result){reply.opened=done.opened.take();replies.push_back(reply);}
   },Err(_)=>break,
  }}
  if !hot_turn{
   let now=Instant::now();
   while let Some(&(at,id))=blocking_deadlines.first(){
    if at>now{break;}
    blocking_deadlines.pop_first();
    if let Some(entry)=blocking.remove(&id){
     entry.cancel.store(true,Ordering::Release);
     if let Some(reply)=complete(entry.job,Err("operation timed out".into())){replies.push_back(reply);}
    }
   }
   while let Some(&(at,id))=network_deadlines.first(){
    if at>now{break;}
    network_deadlines.pop_first();
    if let Some(job)=network.remove(&id){
     sockets.cancel_exchange(id);
     if let Some(reply)=complete(job,Err("operation timed out".into())){replies.push_back(reply);}
    }
   }
   while let Some(&(at,id))=persistent_deadlines.first(){
    if at>now{break;}
    persistent_deadlines.pop_first();
    if let Some(job)=persistent.remove(&id){
     sockets.cancel(id);
     if let Some(reply)=complete(job,Err("operation timed out".into())){replies.push_back(reply);}
    }
   }
   if shard_idx==0&&shared.protocols.has_deferred(){shared.protocols.drain_deferred(&mut replies);}
  }
  if !replies.is_empty(){
   for _ in 0..replies.len(){
    if let Some(deferred)=replies.pop_front().unwrap().try_publish(&shared){replies.push_back(deferred);}
   }
  }
  let deferred_replies=replies.len();
  if !hot_turn{
   if shared.process.requested(){
    if shard_idx==0{shared.direct_sockets.wake_all_listeners_for_shutdown();}
    let stopping=persistent.iter().filter(|(_,job)|builtins::observes_shutdown(&job.effect.request().callee)).map(|(id,_)|*id).collect::<Vec<_>>();
    for id in stopping{if sockets.interrupt_for_shutdown(id){if let Some(job)=persistent.remove(&id){
     let result=shutdown_socket_result(&job.effect.request().callee);
     if let Some(reply)=complete(job,result){replies.push_back(reply);}
    }}}
   }
   let full_sweep=shared.closed.load(Ordering::Acquire)||shared.process.requested();
   if !network.is_empty(){
    let mut cancelled=Vec::new();
    if full_sweep{
     for (&id,job) in network.iter(){if !live(&shared,&job.effect){cancelled.push(id);}}
    }else{
     let mut scanned=0usize;
     let mut last_id=None;
     for (&id,job) in network.range(cancel_cursor_net..){
      last_id=Some(id);
      if !live(&shared,&job.effect){cancelled.push(id);}
      scanned+=1;
      if scanned>=64{break;}
     }
     cancel_cursor_net=if scanned<64{0}else{last_id.map_or(0,|id|id.wrapping_add(1))};
    }
    for id in cancelled{sockets.cancel_exchange(id);if let Some(job)=network.remove(&id){network_deadlines.remove(&(job.deadline,id));job.effect.cancel_wait();}}
   }
   if !persistent.is_empty(){
    let mut cancelled=Vec::new();
    if full_sweep{
     for (&id,job) in persistent.iter(){if !live(&shared,&job.effect){cancelled.push(id);}}
    }else{
     let mut scanned=0usize;
     let mut last_id=None;
     for (&id,job) in persistent.range(cancel_cursor_pers..){
      last_id=Some(id);
      if !live(&shared,&job.effect){cancelled.push(id);}
      scanned+=1;
      if scanned>=64{break;}
     }
     cancel_cursor_pers=if scanned<64{0}else{last_id.map_or(0,|id|id.wrapping_add(1))};
    }
    for id in cancelled{sockets.cancel(id);if let Some(job)=persistent.remove(&id){persistent_deadlines.remove(&(job.deadline,id));job.effect.cancel_wait();}}
   }
   active.poll(&mut sockets,&mut next,&shared.process);
  }
  // Publish new replies on the next turn. When only backpressured replies
  // remain, keep the bounded wait instead of spinning on the full mailbox.
  let timeout=if replies.len()>deferred_replies{Duration::ZERO}else{Duration::from_millis(10)};
  let idle_wait=timeout>Duration::ZERO&&persistent.is_empty()&&network.is_empty()&&blocking.is_empty()&&replies.is_empty()&&pending_adopts.is_empty();
  if idle_wait&&did_socket_work&&sockets.resources()==0{
   let until=Instant::now()+Duration::from_micros(150);
   let mut spins=0u32;
   while !shared.closed.load(Ordering::Acquire){
    if let Ok(msg)=receiver.try_recv(){prefetched=Some(msg);break;}
    std::hint::spin_loop();
    spins=spins.wrapping_add(1);
    if spins&31==0&&Instant::now()>=until{break;}
   }
   if prefetched.is_some(){continue;}
  }
  did_socket_work=false;
  let will_sleep=timeout>Duration::ZERO&&sockets.is_poll_blocking_hint();
  if will_sleep||idle_wait{
   shard.io_sleeping.store(true,Ordering::SeqCst);
   if let Ok(msg)=receiver.try_recv(){
    shard.io_sleeping.store(false,Ordering::Release);
    prefetched=Some(msg);
    continue;
   }
  }
  let poll_result=sockets.poll(timeout);
  if will_sleep||idle_wait{shard.io_sleeping.store(false,Ordering::Release);}
  match poll_result{
   Ok(results)=>{
    if !results.is_empty(){
     did_socket_work=true;
     for result in results{if active.has_read(result.id){active.complete(result.id,result.result);}else if let Some(job)=persistent.remove(&result.id){socket_completion(job,result.result,&mut sockets,&mut replies,&mut owners,&shared);}}
     if !replies.is_empty(){
      for _ in 0..replies.len(){
       if let Some(deferred)=replies.pop_front().unwrap().try_publish(&shared){replies.push_back(deferred);}
      }
     }
    }
   },Err(_)=>break,
  }
  let accepted=sockets.take_accepted();
  if !accepted.is_empty(){
   did_socket_work=true;
   let shard_count=shared.shards.len();
   for (id,stream) in accepted{
    if let Some(job)=persistent.remove(&id){
     let target=if shard_count<=1{shard_idx}else{shared.next_accept_shard.fetch_add(1,Ordering::Relaxed)%shard_count};
     if target==shard_idx{
      let result=sockets.register_accepted(stream).map(sockets::Value::Handle);
      socket_completion(job,result,&mut sockets,&mut replies,&mut owners,&shared);
     }else{
      let target_shard=&shared.shards[target];
      let sent=target_shard.sender.send(ShardMsg::AdoptAccepted{job,stream}).map_err(|e|e.0);
      match sent{
       Ok(())=>{if target_shard.io_sleeping.load(Ordering::SeqCst){let _=target_shard.waker.wake();}},
       Err(ShardMsg::AdoptAccepted{job,..})=>{job.effect.cancel_wait();},
       Err(_)=>unreachable!(),
      }
     }
    }
   }
  }
  for result in sockets.take_exchange_completions(){
   if let Some(job)=network.remove(&result.id){
    if let Some(reply)=complete(job,result.result.map(Value::bytes).map_err(|error|error.to_string())){replies.push_back(reply);}
   }
  }
  if shard.has_retiring.load(Ordering::Acquire)&&shard.has_retiring.swap(false,Ordering::AcqRel){
   let retirements=std::mem::take(&mut *lock(&shard.retiring));
   for fence in retirements{
    let id=fence.actor_id;
    if shard_idx==0{shared.protocols.retire(id);}
    let handles=owners.take_actor_handles(id);
    for handle in handles{active.remove_direct(handle);active.check_scope(handle,Instant::now(),true);sockets.close(handle);owners.remove(handle);shared.direct_sockets.remove(handle);shared.direct_sockets.remove_listener(handle);}
    if shard.has_scoped_direct.load(Ordering::Acquire){
     let mut scoped=lock(&shard.scoped_direct);
     let scoped_handles=scoped.take_actor_handles(id);
     for handle in scoped_handles{
      active.remove_direct(handle);
      if let Some(direct)=shared.direct_sockets.take(handle){
       if !direct.is_materialized(){
        direct.close_now();
        shard.direct_only_sockets.fetch_sub(1,Ordering::Relaxed);
        shard.allocator.release(handle);
       }
      }
     }
     if scoped.is_empty(){shard.has_scoped_direct.store(false,Ordering::Release);}
    }
    if fence.remaining.fetch_sub(1,Ordering::AcqRel)==1{
     if shared.budget.has_actor(id){
      lock(&shared.retiring_budget).push((id,Arc::clone(&fence.done)));
      shared.has_retiring_budget.store(true,Ordering::Release);
      let _=shared.shards[0].waker.wake();
     }else{
      fence.done.store(true,Ordering::Release);
     }
    }
   }
  }
  if shard_idx==0&&shared.has_retiring_budget.load(Ordering::Acquire)&&shared.has_retiring_budget.swap(false,Ordering::AcqRel){
   let pending_budget=std::mem::take(&mut *lock(&shared.retiring_budget));
   if !pending_budget.is_empty(){
    let mut still=Vec::new();
    for (id,done) in pending_budget{
     if shared.budget.has_actor(id){still.push((id,done));}else{done.store(true,Ordering::Release);}
    }
    if !still.is_empty(){
     lock(&shared.retiring_budget).extend(still);
     shared.has_retiring_budget.store(true,Ordering::Release);
    }
   }
  }
  shard.sockets.store(sockets.resources(),Ordering::Release);
 }
 Handle{shared:Arc::clone(&shared)}.close();
 for (_,entry) in blocking{entry.cancel.store(true,Ordering::Release);entry.job.effect.cancel_wait();}
 for (_,job) in network{job.effect.cancel_wait();}
 for (_,job) in persistent{job.effect.cancel_wait();}
 for adopt in pending_adopts{adopt.job.effect.cancel_wait();}
 receiver.close();
 while let Ok(msg)=receiver.try_recv(){
  match msg{
   ShardMsg::Job(job)|ShardMsg::AdoptAccepted{job,..}=>job.effect.cancel_wait(),
   ShardMsg::AdoptScoped{..}=>{},
  }
 }
 for fence in std::mem::take(&mut *lock(&shard.retiring)){
  if fence.remaining.fetch_sub(1,Ordering::AcqRel)==1{fence.done.store(true,Ordering::Release);}
 }
 if shard_idx==0{
  for (_,done) in std::mem::take(&mut *lock(&shared.retiring_budget)){done.store(true,Ordering::Release);}
 }
 drop(replies);
 for reply in completed.try_iter(){drop(reply);}
 for &handle in owners.keys(){shared.direct_sockets.remove(handle);shared.direct_sockets.remove_listener(handle);}
 shared.direct_sockets.close_shard_direct_only(shard_idx);
 drop(sockets);
 if shard_idx==0{shared.direct_sockets.clear();}
 shard.sockets.store(0,Ordering::Release);
 // A blocked filesystem syscall retains its closure/buffer on its worker;
 // it cannot delay VM shutdown or free data still used by that syscall.
 if let Some(pool)=pool{pool.shutdown_detached();}
 if let Some(dns)=dns{dns.shutdown_detached();}
}
fn resolve(arguments:Vec<Value>)->io::Result<Value>{
 let mut args=arguments.into_iter();let(Some(Value::Text(host)),Some(Value::U64(port)))=(args.next(),args.next())else{return Err(input("invalid DNS arguments"))};
 let mut seen=std::collections::HashSet::new();let mut addresses=vec![];
 for address in (host.as_str(),port as u16).to_socket_addrs()?{if seen.insert(address){addresses.push(Value::Text(address.to_string()));if addresses.len()==16{break;}}}
 if addresses.is_empty(){return Err(io::Error::new(io::ErrorKind::NotFound,"DNS returned no addresses"));}let capacity=addresses.len();Ok(Value::Vector{elements:addresses.into(),capacity})
}
fn reject_relative_symlinks(root:&Path,relative:&Path)->io::Result<()>{
 let mut cur=root.to_path_buf();
 for part in relative.components(){
  if matches!(part,Component::CurDir){continue;}
  cur.push(part);
  match cur.symlink_metadata(){
   Ok(meta)=>{
    if meta.file_type().is_symlink(){
     return Err(input("symbolic links are forbidden in standard file I/O"));
    }
   }
   Err(e) if e.kind()==io::ErrorKind::NotFound=>break,
   Err(e)=>return Err(e),
  }
 }
 Ok(())
}
#[inline]
fn is_simple_filename(name:&str)->bool{
 !name.is_empty()
  &&name!="."
  &&name!=".."
  &&!name.bytes().any(|b|matches!(b,b'/'|b'\\'|b'\0'|b':'))
}
fn path(root:&Path,name:&str,write:bool)->io::Result<PathBuf>{
 if is_simple_filename(name){
  // `root` is already canonicalized at driver initialization, so a single-component
  // normal filename cannot traverse out of `root`. Regular-file and non-symlink
  // invariants are enforced by `symlink_metadata` + `file.metadata` (and Unix dev/ino)
  // in `file_operation` (or below for `FS_SIZE`).
  return Ok(root.join(name));
 }
 let relative=Path::new(name);
 if name.is_empty()||name.contains('\0')||relative.components().any(|part|!matches!(part,Component::Normal(_)|Component::CurDir)){
  return Err(input("file path must be relative without parent traversal"));
 }
 reject_relative_symlinks(root,relative)?;
 let candidate=root.join(relative);
 let resolved=match candidate.canonicalize(){
  Ok(path)=>path,
  Err(error) if write&&error.kind()==io::ErrorKind::NotFound=>{
   // Do not treat a dangling final symlink as a new file: opening it
   // would create the symlink target rather than the requested path.
   match candidate.symlink_metadata(){
    Ok(_)=>return Err(error),Err(missing) if missing.kind()==io::ErrorKind::NotFound=>{},Err(error)=>return Err(error),
   }
   let parent=candidate.parent().ok_or_else(||input("file parent missing"))?.canonicalize()?;
   parent.join(candidate.file_name().ok_or_else(||input("file name missing"))?)
  },
  Err(error)=>return Err(error),
 };
 if !resolved.starts_with(root){return Err(input("file path resolves outside configured root"));}
 match resolved.metadata(){
  Ok(metadata) if !metadata.is_file()=>return Err(input("standard file I/O requires a regular file")),
  Ok(_)=>{},Err(error) if write&&error.kind()==io::ErrorKind::NotFound=>{},Err(error)=>return Err(error),
 }
 Ok(resolved)
}
fn check(shared:&Shared,cancel:&AtomicBool,deadline:Instant)->io::Result<()>{
 if !shared.closed.load(Ordering::Acquire)&&!cancel.load(Ordering::Acquire)&&Instant::now()<deadline{Ok(())}else{Err(io::Error::new(io::ErrorKind::Interrupted,"file operation cancelled or expired"))}
}
fn file_operation(shared:&Shared,callee:&str,arguments:Vec<Value>,cancel:&AtomicBool,deadline:Instant)->io::Result<Value>{
 check(shared,cancel,deadline)?;
 if callee.starts_with("std::store::") { return shared.stores.execute(shared,callee,&arguments); }
 if filesystem::is_stream_op(callee) { return shared.files.execute(shared,callee,&arguments); }
 if matches!(callee,builtins::INPUT_LINE|builtins::INPUT_CHARS) {
  if !shared.config.stdin_enabled {return Err(input("standard input is unavailable in this execution context"));}
  let count=match arguments.as_slice(){[]=>None,[Value::U64(n)]=>Some(*n as usize),_=>return Err(input("invalid input request"))};
  return console::read(count,shared.config.max_bytes,||check(shared,cancel,deadline));
 }
 let mut arguments=arguments.into_iter();
 if callee==builtins::WRITE_STDERR {
  let Some(Value::Text(s))=arguments.next() else{return Err(input("expected stderr text"));};
  io::stderr().lock().write_all(s.as_bytes())?;
  return Ok(Value::Bool(true));
 }
 if callee==builtins::OS_GETENV {
  let Some(Value::Text(key))=arguments.next() else {return Err(input("expected environment key"));};
  return Ok(shared.config.environment.get(&key).map_or(Value::None,|v|Value::Some(Box::new(Value::Text(v.clone())))));
 }
 if callee==builtins::STRONG_RAND_BYTES {
  let Some(Value::U64(n))=arguments.next() else {return Err(input("missing random byte count"));};
  let mut bytes=vec![0; usize::try_from(n).ok().filter(|n|*n<=shared.config.max_bytes).ok_or_else(||input("random byte limit exceeded"))?];
  check(shared,cancel,deadline)?;
  getrandom::fill(&mut bytes).map_err(|e|io::Error::other(e.to_string()))?;
  return Ok(Value::bytes(bytes));
 }
 let Some(Value::Text(name))=arguments.next() else{return Err(input("file path missing"));};
 if filesystem::handles(callee) {
  check(shared,cancel,deadline)?;
  return filesystem::run(shared, callee, &name, arguments.next(), cancel, deadline);
 }
 let append=matches!(callee,builtins::FS_APPEND|builtins::FS_APPEND_TEXT);
 let write=append||matches!(callee,builtins::FS_WRITE|builtins::FS_WRITE_TEXT);
 check(shared,cancel,deadline)?;let path=path(&shared.config.root,&name,write)?;check(shared,cancel,deadline)?;
 if callee==builtins::FS_SIZE{
  let meta=path.symlink_metadata()?;
  if meta.file_type().is_symlink()||!meta.file_type().is_file(){return Err(input("standard file I/O requires a regular non-symlink file"));}
  return Ok(Value::U64(meta.len()));
 }
 let data=arguments.next().ok_or_else(||input("file data/limit missing"))?;
 if write{
  let bytes=match data{Value::Bytes(bytes)=>bytes,Value::Text(text)=>text.into_bytes().into(),_=>return Err(input("write data missing"))};
  #[cfg(any(all(target_os="linux",any(target_arch="x86_64",target_arch="aarch64")),target_os="macos"))]
  let mut file={
   use std::os::unix::fs::OpenOptionsExt;
   #[cfg(all(target_os="linux",target_arch="x86_64"))]
   const FLAGS:(i32,i32)=(0x800|0x20000,40);
   #[cfg(all(target_os="linux",target_arch="aarch64"))]
   const FLAGS:(i32,i32)=(0x800|0x10000,40);
   #[cfg(target_os="macos")]
   const FLAGS:(i32,i32)=(0x4|0x100,62);
   let mut opts=OpenOptions::new();
   opts.write(true).create(true).append(append).custom_flags(FLAGS.0);
   opts.open(&path).map_err(|e|if e.raw_os_error()==Some(FLAGS.1){input("standard file I/O requires a regular non-symlink file")}else{e})?
  };
  #[cfg(not(any(all(target_os="linux",any(target_arch="x86_64",target_arch="aarch64")),target_os="macos")))]
  let mut file={
   let pre_meta=path.symlink_metadata().ok();
   if let Some(ref pre)=pre_meta{
    if pre.file_type().is_symlink()||!pre.file_type().is_file(){
     return Err(input("standard file I/O requires a regular non-symlink file"));
    }
   }
   OpenOptions::new().write(true).create(true).append(append).open(&path)?
  };
  let post_meta=file.metadata()?;
  if !post_meta.is_file(){return Err(input("opened file is not a regular file"));}
  if !append{file.set_len(0)?;}
  for chunk in bytes.chunks(256*1024){check(shared,cancel,deadline)?;file.write_all(chunk)?;}
  Ok(Value::U64(bytes.len() as u64))
 }else{
  let Value::U64(first)=data else{return Err(input("read limit or offset missing"));};
  #[cfg(any(all(target_os="linux",any(target_arch="x86_64",target_arch="aarch64")),target_os="macos"))]
  let mut file={
   use std::os::unix::fs::OpenOptionsExt;
   #[cfg(all(target_os="linux",target_arch="x86_64"))]
   const FLAGS:(i32,i32)=(0x800|0x20000,40);
   #[cfg(all(target_os="linux",target_arch="aarch64"))]
   const FLAGS:(i32,i32)=(0x800|0x10000,40);
   #[cfg(target_os="macos")]
   const FLAGS:(i32,i32)=(0x4|0x100,62);
   let mut opts=OpenOptions::new();
   opts.read(true).custom_flags(FLAGS.0);
   opts.open(&path).map_err(|e|if e.raw_os_error()==Some(FLAGS.1){input("standard file I/O requires a regular non-symlink file")}else{e})?
  };
  #[cfg(not(any(all(target_os="linux",any(target_arch="x86_64",target_arch="aarch64")),target_os="macos")))]
  let mut file={
   let pre_meta=path.symlink_metadata()?;
   if pre_meta.file_type().is_symlink()||!pre_meta.file_type().is_file(){
    return Err(input("standard file I/O requires a regular non-symlink file"));
   }
   std::fs::File::open(&path)?
  };
  let post_meta=file.metadata()?;
  if !post_meta.is_file(){return Err(input("opened file is not a regular file"));}
  let file_len=post_meta.len();
  let ranged=callee==builtins::FS_READ_RANGE;
  let limit=if ranged{
   let Some(Value::U64(limit))=arguments.next() else{return Err(input("range limit missing"));};
   if first>=file_len{return Ok(Value::Bytes(vec![].into()));}
   file.seek(SeekFrom::Start(first))?;
   limit
  }else{
   if file_len>first{return Err(io::Error::new(io::ErrorKind::InvalidData,"file exceeds max_bytes"));}
   first
  } as usize;
  let initial_cap=if ranged{
   usize::try_from(file_len.saturating_sub(first)).unwrap_or(limit).min(limit)
  }else{
   usize::try_from(file_len).unwrap_or(limit).min(limit)
  };
  // Fast path for regular binary reads <= 64 KiB: read into thread-local scratch
  // (avoiding 256 KiB Vec reallocation + zero-fill and extra EOF probe syscall)
  // and return a pooled SharedBytes.
  if !ranged&&callee!=builtins::FS_READ_TEXT&&initial_cap<=64*1024{
   thread_local!{
    static FS_READ_SCRATCH:std::cell::RefCell<Box<[u8;65537]>>=std::cell::RefCell::new(Box::new([0u8;65537]));
   }
   let fast_res=FS_READ_SCRATCH.with(|cell|->io::Result<Option<Value>>{
    let mut scratch=cell.borrow_mut();
    let probe_cap=(initial_cap+1).min(scratch.len());
    let mut pos=0usize;
    loop{
     check(shared,cancel,deadline)?;
     match file.read(&mut scratch[pos..probe_cap]){
      Ok(0)=>{
       return Ok(Some(Value::Bytes(celc_mir::sum_layout::SharedBytes::from_slice_pooled(&scratch[..pos]))));
      }
      Ok(n)=>{
       pos+=n;
       if pos>limit{return Err(io::Error::new(io::ErrorKind::InvalidData,"file exceeds max_bytes"));}
       if pos==initial_cap&&pos<probe_cap{
        // Regular file returned exact fstat length when asked for initial_cap+1 bytes:
        // verify EOF only if initial_cap == 0 or file may have grown.
        return Ok(Some(Value::Bytes(celc_mir::sum_layout::SharedBytes::from_slice_pooled(&scratch[..pos]))));
       }
       if pos==probe_cap{
        // File grew concurrently past initial_cap; fall back to Vec loop with prefix.
        return Ok(None);
       }
      }
      Err(error) if error.kind()==io::ErrorKind::Interrupted=>continue,
      Err(error)=>return Err(error),
     }
    }
   })?;
   if let Some(val)=fast_res{return Ok(val);}
   // Rewind and read with the general Vec loop if file grew past initial_cap.
   file.seek(SeekFrom::Start(0))?;
  }
  let mut bytes=Vec::with_capacity(initial_cap);
  let mut pos=0usize;
  loop{
   check(shared,cancel,deadline)?;
   let remaining=limit-pos;
   if ranged&&remaining==0{break;}
   let want=if remaining==0{1}else if pos<initial_cap{(initial_cap-pos).min(256*1024)}else{remaining.min(64*1024)};
   if bytes.len()<pos+want{bytes.resize(pos+want,0);}
   match file.read(&mut bytes[pos..pos+want]){
    Ok(0)=>{bytes.truncate(pos);break;}
    Ok(n)=>{
     if n>limit-pos{return Err(io::Error::new(io::ErrorKind::InvalidData,"file exceeds max_bytes"));}
     pos+=n;
     bytes.truncate(pos);
     if !ranged&&pos==initial_cap&&pos<limit{
      // Verify EOF in a single 1-byte probe if file didn't grow concurrently.
      let mut probe=[0u8;1];
      match file.read(&mut probe){
       Ok(0)=>break,
       Ok(1)=>{bytes.push(probe[0]);pos+=1;}
       Err(e) if e.kind()==io::ErrorKind::Interrupted=>continue,
       Err(e)=>return Err(e),
       Ok(_)=>unreachable!(),
      }
     }
    }
    Err(error) if error.kind()==io::ErrorKind::Interrupted=>continue,
    Err(error)=>return Err(error),
   }
  }
  if callee==builtins::FS_READ_TEXT{String::from_utf8(bytes).map(Value::Text).map_err(|_|io::Error::new(io::ErrorKind::InvalidData,"file is not valid UTF-8"))}
  else{Ok(Value::Bytes(bytes.into()))}
 }
}

#[cfg(test)]
mod tcp_partial_write_tests {
 use super::*;
 use std::io::Read;
 use std::net::TcpListener;

 #[test]
 fn tcp_write_request_resumes_partial_write_via_write_partial() {
  let listener = TcpListener::bind("127.0.0.1:0").unwrap();
  let addr = listener.local_addr().unwrap();
  let mut reactor = sockets::Reactor::new(16, 16).unwrap();
  let deadline = Instant::now() + Duration::from_secs(5);
  reactor.submit(1, sockets::Request::Connect(addr), deadline).unwrap();
  let (mut server, _) = listener.accept().unwrap();
  let handle = loop {
   let done = reactor.poll(Duration::from_millis(20)).unwrap();
   if let Some(c) = done.into_iter().find(|c| c.id == 1) {
    match c.result.unwrap() {
     sockets::Value::Handle(h) => break h,
     other => panic!("unexpected connect result: {other:?}"),
    }
   }
  };
  let direct = reactor.direct_tcp(handle).expect("direct tcp handle");
  direct.set_owner(1);
  let chunk = vec![0x5Au8; 64 * 1024];
  let mut total_complete = 0usize;
  let mut partial = None;
  for _ in 0..512 {
   match direct.try_write_raw_partial(1, &chunk, 128 * 1024) {
    sockets::DirectWrite::Complete(n) => total_complete += n as usize,
    sockets::DirectWrite::Partial(p) => {
     partial = Some(p);
     break;
    }
    sockets::DirectWrite::Retry => break,
   }
  }
  if let Some(p) = partial {
   let expected_total = total_complete + chunk.len();
   reactor.submit(2, sockets::Request::WritePartial(handle, p), deadline).unwrap();
   let reader = std::thread::spawn(move || {
    let mut received = vec![0u8; expected_total];
    server.read_exact(&mut received).unwrap();
    received
   });
   let written = loop {
    let done = reactor.poll(Duration::from_millis(20)).unwrap();
    if let Some(c) = done.into_iter().find(|c| c.id == 2) {
     break c.result.expect("WritePartial must succeed");
    }
   };
   assert!(matches!(written, sockets::Value::Count(n) if n == chunk.len() as u64));
   let received = reader.join().unwrap();
   assert!(received.iter().all(|&b| b == 0x5A));
  }
 }

 #[test]
 fn reactor_deferred_accept_distributes_handles_across_tagged_shards() {
  let slots = sockets::SocketSlots::unbounded();
  let mut listener_reactor = sockets::Reactor::unbounded().unwrap()
   .with_shared_slots(slots.clone())
   .with_handle_shard(0)
   .with_deferred_accept(true);
  let mut worker_reactor = sockets::Reactor::unbounded().unwrap()
   .with_shared_slots(slots)
   .with_handle_shard(1)
   .with_deferred_accept(true);
  let deadline = Instant::now() + Duration::from_secs(5);
  listener_reactor.submit(1, sockets::Request::Listen("127.0.0.1:0".parse().unwrap()), deadline).unwrap();
  let listener_handle = match listener_reactor.poll(Duration::from_millis(20)).unwrap().pop().unwrap().result.unwrap() {
   sockets::Value::Handle(h) => h,
   other => panic!("unexpected listen result: {other:?}"),
  };
  assert_eq!(sockets::handle_shard_index(listener_handle), 0);
  listener_reactor.submit(2, sockets::Request::LocalAddr(listener_handle), deadline).unwrap();
  let addr: SocketAddr = match listener_reactor.poll(Duration::from_millis(20)).unwrap().pop().unwrap().result.unwrap() {
   sockets::Value::Address(a) => a.parse().unwrap(),
   other => panic!("unexpected local_addr result: {other:?}"),
  };
  listener_reactor.submit(3, sockets::Request::Accept(listener_handle), deadline).unwrap();
  let mut client = std::net::TcpStream::connect(addr).unwrap();
  let accepted = loop {
   let _ = listener_reactor.poll(Duration::from_millis(20)).unwrap();
   let mut batch = listener_reactor.take_accepted();
   if let Some(item) = batch.pop() { break item; }
  };
  assert_eq!(accepted.0, 3);
  let accepted_handle = worker_reactor.register_accepted(accepted.1).unwrap();
  assert_eq!(sockets::handle_shard_index(accepted_handle), 1);
  assert!(worker_reactor.contains(accepted_handle));
  assert!(!listener_reactor.contains(accepted_handle));
  std::io::Write::write_all(&mut client, b"ping").unwrap();
  worker_reactor.submit(4, sockets::Request::ReadExact(accepted_handle, 4), deadline).unwrap();
  let data = loop {
   let done = worker_reactor.poll(Duration::from_millis(20)).unwrap();
   if let Some(c) = done.into_iter().find(|c| c.id == 4) {
    match c.result.unwrap() {
     sockets::Value::Bytes(b) => break b,
     other => panic!("unexpected read result: {other:?}"),
    }
   }
  };
  assert_eq!(data, b"ping");
 }

 #[test]
 fn file_workers_follows_runtime_workers_when_unset() {
  let driver = Driver::start(Config::default(), crate::process::Context::default(), 3).unwrap();
  assert_eq!(driver.handle.shared.config.file_workers, 3);
  drop(driver);
  let explicit = Driver::start(
   Config { file_workers: 5, ..Config::default() },
   crate::process::Context::default(),
   3,
  ).unwrap();
  assert_eq!(explicit.handle.shared.config.file_workers, 5);
  drop(explicit);
 }

 #[test]
 fn blocking_effect_wakes_owning_shard_without_poll_timeout() {
  use cel_code_lifetime::CodeImage;
  use crate::local_actor::Catalog;
  use crate::owned_async::Options as FrameOptions;
  use crate::scheduled_actor::{Config as ServiceConfig, Service};
  use cel_runtime::Vm;

  let dir = std::env::temp_dir().join(format!("cel_std_io_waker_test_{}", std::process::id()));
  let _ = std::fs::remove_dir_all(&dir);
  std::fs::create_dir_all(&dir).unwrap();

  let source = r#"
actor FsProbe {
    state {}
    async RoundTrip(path: String, payload: Binary): Result<u64, String> ->
        _ = (await std::fs::write(clone(path), clone(payload)))?,
        data = (await std::fs::read(path, 4096))?,
        return Ok(len(data))
    .
}
"#;
  let parsed = celc_parser::parse(source).unwrap();
  let prepared = celc_actor::local_actor::prepare(&parsed).unwrap();
  let image = Arc::new(CodeImage::new(1, [11; 32], 1, ()));
  let catalog = Arc::new(Catalog::compile(&prepared, Arc::clone(&image)).unwrap());

  // workers=4 creates 2 std_io shards; round-robin blocking ops hit both shard 0 and shard 1.
  let mut vm = Vm::new(4, 256).unwrap();
  let io_cfg = Config { root: dir.clone(), file_workers: 4, ..Config::default() };
  let service = Service::attach_local(
   &vm,
   ServiceConfig { max_actors: 16, frame: FrameOptions::default(), ..Default::default() },
   Arc::clone(&catalog),
   0,
   Some(io_cfg),
  ).unwrap();

  let plan = catalog.plans()["FsProbe"].clone();
  let h = plan.contract().handlers.iter().find(|h| h.name == "RoundTrip").unwrap();
  let actor = service.spawn(plan.clone(), Arc::clone(&image), 0).unwrap();
  let payload = vec![0x42u8; 256];

  // Warmup both shards (2 roundtrips = 4 blocking ops).
  for _ in 0..2 {
   let call = actor.try_call(h.id, vec![Value::Text("probe.bin".into()), Value::bytes(payload.clone())]).unwrap();
   let _ = call.receiver().recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
  }

  let mut samples_us = Vec::with_capacity(12);
  for _ in 0..12 {
   let t0 = Instant::now();
   let call = actor.try_call(h.id, vec![Value::Text("probe.bin".into()), Value::bytes(payload.clone())]).unwrap();
   let _ = call.receiver().recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
   samples_us.push(t0.elapsed().as_micros() as u64);
  }
  samples_us.sort_unstable();
  let p50_us = samples_us[samples_us.len() / 2];

  drop(service);
  vm.shutdown();
  let _ = std::fs::remove_dir_all(&dir);

  // Before fixing shard_waker, every op on shard 1 waited ~10ms for sockets.poll timeout.
  assert!(
   p50_us < 5_000,
   "blocking effect p50 latency too high ({p50_us} us, samples={samples_us:?}); shard waker regression?"
  );
 }

 #[test]
 fn owner_index_100k_handles_o_own_actor_retire() {
  let mut owners = OwnerIndex::default();
  for actor_id in 1u64..=50_000 {
   let h1 = actor_id * 2 - 1;
   let h2 = actor_id * 2;
   owners.insert(h1, SocketOwner { actor: Weak::new(), actor_id, scope: None });
   owners.insert(h2, SocketOwner { actor: Weak::new(), actor_id, scope: None });
  }
  assert_eq!(owners.map.len(), 100_000);
  let t0 = Instant::now();
  let mut retired = 0usize;
  for actor_id in 1u64..=100 {
   let handles = owners.take_actor_handles(actor_id);
   assert_eq!(handles.len(), 2);
   for h in handles {
    assert!(owners.remove(h).is_some());
    retired += 1;
   }
  }
  let elapsed = t0.elapsed();
  assert_eq!(retired, 200);
  assert_eq!(owners.map.len(), 99_800);
  assert!(
   elapsed < Duration::from_millis(50),
   "retiring 100 actors out of 100k handles took {elapsed:?}, expected O(actor_sockets)"
  );
 }
}
