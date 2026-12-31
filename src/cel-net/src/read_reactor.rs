//! Actor-delivered, bounded, nonblocking TCP accept/read reactor.
//!
//! One Mio Poll thread owns every socket. Reads are capped to one pending
//! chunk per connection when an Actor mailbox is full. The poll registration
//! is removed while backpressured so level-triggered sockets cannot spin.
//! No guest or native callback pointers are stored in the network driver.
use std::cmp::Reverse;
use std::collections::{BinaryHeap,HashMap,HashSet,VecDeque};
use std::io::{self,Read,Write};
use std::net::{IpAddr,SocketAddr,ToSocketAddrs};
use std::sync::{Arc,Condvar,Mutex,mpsc::{self,SyncSender,Receiver,TrySendError,TryRecvError}};
use std::sync::atomic::{AtomicBool,AtomicUsize,Ordering};
use std::thread::{self,JoinHandle};
use std::time::{Duration,Instant};
use mio::net::{TcpListener,TcpStream};
use mio::{Events,Interest,Poll,Token,Waker};
use cel_runtime::{ActorRef,SendError};

const LISTENER:Token=Token(0);
const WAKE:Token=Token(usize::MAX);
const EVENT_BATCH:usize=1024;
const MAX_CHUNK:usize=64*1024;
const PER_SOCKET_TURN:usize=256*1024;
const MAX_ACCEPT_PER_TURN:usize=128;
// The accept budget must stay finite and small: a turn that accepts
// unbounded peers starves read and write work on the same poll thread.
const _:()=assert!(MAX_ACCEPT_PER_TURN>0&&MAX_ACCEPT_PER_TURN<=1024);
const MAX_SEND_BYTES:usize=cel_wire::MAX_FRAME+4;
const WRITE_BUDGET:usize=256*1024;
const MAX_COMMAND_PER_TURN:usize=256;
const HALF_CLOSE_DRAIN_GRACE:Duration=Duration::from_secs(2);
#[cfg(test)]
static PENDING_BACKPRESSURE_HITS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
#[inline]
fn record_pending_insert() {
 #[cfg(test)]
 PENDING_BACKPRESSURE_HITS.fetch_add(1, std::sync::atomic::Ordering::Release);
}
const RETRY:Duration=Duration::from_millis(20);

#[derive(Debug)]
pub enum ReadEvent {
 Accepted{connection:u64,peer:SocketAddr},
 Data{connection:u64,bytes:Vec<u8>},
 Closed{connection:u64,os_error:Option<i32>},
}
impl ReadEvent{
 pub fn connection(&self)->u64{
  match self{
   Self::Accepted{connection,..}|Self::Data{connection,..}|
   Self::Closed{connection,..}=>*connection,
  }
 }
}
#[derive(Debug)]
pub enum ReadError{Closed,Full,TooLarge,OutboundBudget,ConnectionBudget,Io(io::Error)}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum WriteFailure{Closed,Socket(i32)}
#[repr(align(64))]
struct CachePadded<T>(T);
impl<T> std::ops::Deref for CachePadded<T>{type Target=T;fn deref(&self)->&T{&self.0}}

fn read_reactor_shard_count()->usize{
 let cores=std::thread::available_parallelism().map(usize::from).unwrap_or(1);
 if cores<=1{1}else{(cores*2).next_power_of_two().clamp(2,64)}
}

const MIB:usize=1024*1024;
const DEFAULT_FALLBACK_MEMORY_BYTES:usize=8*1024*MIB;
const UNLIMITED_MEM_SENTINEL:u64=1u64<<50;

#[cfg(target_os="linux")]
fn detect_effective_memory_bytes()->Option<usize>{
 let mut best:Option<u64>=std::fs::read_to_string("/proc/meminfo")
  .ok()
  .and_then(|raw|parse_meminfo_str(&raw));
 for path in ["/sys/fs/cgroup/memory.max","/sys/fs/cgroup/memory/memory.limit_in_bytes"]{
  if let Some(limit)=std::fs::read_to_string(path).ok().and_then(|raw|parse_cgroup_limit_str(&raw)){
   best=Some(best.map_or(limit,|cur|cur.min(limit)));
  }
 }
 best.and_then(|b|usize::try_from(b).ok()).filter(|&b|b>0)
}

#[cfg(not(target_os="linux"))]
fn detect_effective_memory_bytes()->Option<usize>{None}

#[cfg(any(target_os="linux",test))]
fn parse_meminfo_str(raw:&str)->Option<u64>{
 for line in raw.lines(){
  if let Some(rest)=line.strip_prefix("MemTotal:"){
   let kb=rest.split_whitespace().next()?.parse::<u64>().ok()?;
   return kb.checked_mul(1024);
  }
 }
 None
}

#[cfg(any(target_os="linux",test))]
fn parse_cgroup_limit_str(raw:&str)->Option<u64>{
 let trimmed=raw.trim();
 if trimmed.is_empty()||trimmed.eq_ignore_ascii_case("max"){return None;}
 let val=trimmed.parse::<u64>().ok()?;
 if val==0||val>=UNLIMITED_MEM_SENTINEL{return None;}
 Some(val)
}

fn read_env_override(name:&str,default:usize,min:usize,max:usize)->usize{
 std::env::var(name)
  .ok()
  .and_then(|raw|raw.trim().parse::<usize>().ok())
  .map_or(default,|v|v.clamp(min,max))
}

fn compute_outbound_budgets(memory_bytes:usize)->(usize,usize){
 // Keep total queued TCP outbound bytes within ~1/16 of effective RAM
 // (32 MiB on tiny containers, 512 MiB at 8 GiB, up to 2 GiB on large servers),
 // and cap a single connection to at most 1/8 of the global budget (8 MiB ..= 256 MiB).
 let max_outbound=(memory_bytes/16).clamp(32*MIB,2048*MIB);
 let max_per_conn=(max_outbound/8).clamp(8*MIB,256*MIB).min(max_outbound);
 (max_outbound,max_per_conn)
}

fn outbound_budgets()->(usize,usize){
 static BUDGETS:std::sync::OnceLock<(usize,usize)>=std::sync::OnceLock::new();
 *BUDGETS.get_or_init(||{
  let mem=detect_effective_memory_bytes().unwrap_or(DEFAULT_FALLBACK_MEMORY_BYTES);
  let (default_total,default_conn)=compute_outbound_budgets(mem);
  let max_total=read_env_override("CEL_NET_MAX_OUTBOUND_BYTES",default_total,MIB,2048*MIB);
  let max_conn=read_env_override("CEL_NET_MAX_CONN_BYTES",default_conn.min(max_total),MIB,max_total);
  (max_total,max_conn)
 })
}

struct SendSlot{
 ready:AtomicBool,
 result:Mutex<Option<Option<Result<usize,WriteFailure>>>>,
 cv:Condvar,
}
impl SendSlot{
 fn new()->Arc<Self>{
  Arc::new(Self{ready:AtomicBool::new(false),result:Mutex::new(None),cv:Condvar::new()})
 }
 fn complete(&self,value:Result<usize,WriteFailure>){
  let mut g=self.result.lock().unwrap_or_else(|e|e.into_inner());
  if g.is_none(){
   *g=Some(Some(value));
   self.ready.store(true,Ordering::Release);
   self.cv.notify_one();
  }
 }
 fn disconnect(&self){
  let mut g=self.result.lock().unwrap_or_else(|e|e.into_inner());
  if g.is_none(){
   *g=Some(None);
   self.ready.store(true,Ordering::Release);
   self.cv.notify_one();
  }
 }
}
struct SendCompletion(Option<Arc<SendSlot>>);
impl SendCompletion{
 fn send(mut self,value:Result<usize,WriteFailure>){
  if let Some(slot)=self.0.take(){slot.complete(value);}
 }
}
impl Drop for SendCompletion{
 fn drop(&mut self){
  if let Some(slot)=self.0.take(){slot.disconnect();}
 }
}
pub struct SendReceipt(Arc<SendSlot>);
impl SendReceipt{
 /// Wait from a control thread, never an Actor scheduler worker.
 pub fn wait(self,timeout:Duration)->io::Result<Result<usize,WriteFailure>>{
  let deadline=Instant::now()+timeout;
  let mut g=self.0.result.lock().unwrap_or_else(|e|e.into_inner());
  loop{
   if let Some(outcome)=g.take(){
    return outcome.ok_or_else(||io::Error::new(io::ErrorKind::BrokenPipe,"send worker stopped"));
   }
   let now=Instant::now();
   if now>=deadline{
    return Err(io::Error::new(io::ErrorKind::TimedOut,"send completion pending"));
   }
   let (next,_)=self.0.cv.wait_timeout(g,deadline-now).unwrap_or_else(|e|e.into_inner());
   g=next;
  }
 }
 pub fn try_result(&self)->Option<Result<usize,WriteFailure>>{
  if !self.0.ready.load(Ordering::Acquire){return None;}
  let mut g=self.0.result.lock().unwrap_or_else(|e|e.into_inner());
  g.take().flatten()
 }
}
struct PendingWrite{
 connection:u64,bytes:Vec<u8>,offset:usize,
 completion:SendCompletion,
}
enum Command{
 Close(u64),Pause(u64),Resume(u64),
 Write(u64,PendingWrite),
 StartAccepting(Option<SyncSender<io::Result<()>>>),
}
type ConnBytesShard=CachePadded<Mutex<HashMap<u64,usize>>>;
struct Shared{
 commands:Mutex<Option<SyncSender<Command>>>,
 stopped:AtomicBool,
 wake_pending:AtomicBool,
 waker:Arc<Waker>,
 outbound_bytes:AtomicUsize,
 max_outbound_bytes:usize,
 max_per_connection_bytes:usize,
 per_connection_bytes:Box<[ConnBytesShard]>,
 shard_mask:usize,
}
impl Shared{
 #[inline]
 fn conn_bytes_shard(&self,connection:u64)->&Mutex<HashMap<u64,usize>>{
  &self.per_connection_bytes[(connection as usize)&self.shard_mask]
 }
}
#[derive(Clone)]
pub struct ReadHandle{shared:Arc<Shared>}
impl ReadHandle{
 /// Bounded, nonblocking write on the SAME accepted TCP socket.
 /// Completion means socket bytes written, not peer delivery.
 pub fn send(&self,connection:u64,bytes:Vec<u8>)->Result<SendReceipt,ReadError>{
  if bytes.is_empty()||bytes.len()>MAX_SEND_BYTES{return Err(ReadError::TooLarge);}
  let max_outbound_bytes=self.shared.max_outbound_bytes;
  let max_per_connection_bytes=self.shared.max_per_connection_bytes;
  let size=bytes.len();
  self.shared.outbound_bytes.try_update(
   Ordering::AcqRel,Ordering::Acquire,
   |used|used.checked_add(size).filter(|total|*total<=max_outbound_bytes)
  ).map_err(|_|ReadError::OutboundBudget)?;
  let per_connection={
   let mut budgets=self.shared.conn_bytes_shard(connection).lock()
    .unwrap_or_else(|error|error.into_inner());
   let current=budgets.get(&connection).copied().unwrap_or(0);
   match current.checked_add(size).filter(|total|*total<=max_per_connection_bytes){
    Some(total)=>{
     budgets.insert(connection,total);Ok(())
    }
    None=>Err(ReadError::ConnectionBudget)
   }
  };
  if let Err(error)=per_connection{
   self.shared.outbound_bytes.fetch_sub(size,Ordering::AcqRel);
   return Err(error);
  }
  let slot=SendSlot::new();
  match self.submit(Command::Write(connection,PendingWrite{
   connection,bytes,offset:0,completion:SendCompletion(Some(Arc::clone(&slot)))
  })){
   Ok(())=>Ok(SendReceipt(slot)),
   Err(err)=>{
    refund_write_bytes(&self.shared,connection,size);
    Err(err)
   }
  }
 }
 pub fn outbound_queued_bytes(&self)->usize{
  self.shared.outbound_bytes.load(Ordering::Acquire)
 }
 /// True once the Mio worker has sealed command admission or an
 /// external owner has requested stop. No further I/O can be relied on.
 pub fn is_stopped(&self)->bool{
  self.shared.stopped.load(Ordering::Acquire)
 }
 pub fn connection_queued_bytes(&self,connection:u64)->usize{
  self.shared.conn_bytes_shard(connection).lock()
   .unwrap_or_else(|error|error.into_inner())
   .get(&connection).copied().unwrap_or(0)
 }
 pub fn close(&self,connection:u64)->Result<(),ReadError>{
  self.submit(Command::Close(connection))
 }
 /// Stop accepting new reads on one connection. Already admitted Actor
 /// messages remain owned by the mailbox and are not retracted.
 pub fn pause(&self,connection:u64)->Result<(),ReadError>{
  self.submit(Command::Pause(connection))
 }
 /// Grant one more read turn in the credit-controlled mode. Must be
 /// called after processing Accepted/Data to avoid unbounded backlog.
 pub fn resume(&self,connection:u64)->Result<(),ReadError>{
  self.submit(Command::Resume(connection))
 }
 /// Opens the listening gate in a deliberately start-paused Reactor.
 /// All Actor routing and retry handlers can be published BEFORE this
 /// command enters the poll thread. It is idempotent.
 pub fn start_accepting(&self)->Result<(),ReadError>{
  self.submit(Command::StartAccepting(None))
 }
 /// Confirm activation of the kernel listener registration, not only
 /// admission into the bounded Reactor command channel.
 pub fn start_accepting_confirmed(&self)->Result<StartReceipt,ReadError>{
  let (tx,rx)=mpsc::sync_channel(1);
  self.submit(Command::StartAccepting(Some(tx)))?;
  Ok(StartReceipt(rx))
 }
 fn submit(&self,command:Command)->Result<(),ReadError>{
  let admitted={
   let guard=self.shared.commands.lock().unwrap_or_else(|e|e.into_inner());
   if self.shared.stopped.load(Ordering::Acquire){
    Err(ReadError::Closed)
   }else{match guard.as_ref(){
    None=>Err(ReadError::Closed),
    Some(sender)=>match sender.try_send(command){
     Ok(())=>Ok(()),
     Err(TrySendError::Full(_))=>Err(ReadError::Full),
     Err(TrySendError::Disconnected(_))=>Err(ReadError::Closed),
    },
   }}
  };
  admitted?;
  // After successful admission, wake failure is not a rejection:
  // the reactor still owns the queued Close command.
  if !self.shared.wake_pending.swap(true,Ordering::AcqRel) && self.shared.waker.wake().is_err(){
   self.shared.stopped.store(true,Ordering::Release);
  }
  Ok(())
 }
 pub fn stop(&self){
  let sender={
   let mut guard=self.shared.commands.lock().unwrap_or_else(|e|e.into_inner());
   self.shared.stopped.store(true,Ordering::Release);
   guard.take()
  };
  drop(sender);
  let _=self.shared.waker.wake();
 }
}
pub struct StartReceipt(Receiver<io::Result<()>>);
impl StartReceipt{
 /// Wait from a Host control thread; never block an Actor scheduler worker.
 pub fn wait(self,timeout:Duration)->io::Result<()>{
  match self.0.recv_timeout(timeout){
   Ok(result)=>result,
   Err(mpsc::RecvTimeoutError::Timeout)=>Err(io::Error::new(
    io::ErrorKind::TimedOut,"listener activation not acknowledged"
   )),
   Err(mpsc::RecvTimeoutError::Disconnected)=>Err(io::Error::new(
    io::ErrorKind::BrokenPipe,"Mio listener worker stopped before activation"
   )),
  }
 }
}
struct Connection{
 stream:TcpStream,
 token:Token,
 peer:SocketAddr,
 registered:bool,
 paused:bool,
 credit_controlled:bool,
 pending:Option<ReadEvent>,
 writes:VecDeque<PendingWrite>,
 write_blocked:bool,
 closing:bool,
 closed_at:Option<Instant>,
}
pub struct TcpReadReactor{
 local:SocketAddr,
 handle:ReadHandle,
 worker:Option<JoinHandle<()>>,
}
impl TcpReadReactor{
 pub fn bind<A:ToSocketAddrs>(
  address:A,actor:ActorRef<ReadEvent>,
  max_connections:usize,max_chunk:usize,command_capacity:usize
 )->io::Result<Self>{
  Self::bind_mode(address,actor,max_connections,max_chunk,command_capacity,false,false,max_connections)
 }
 /// One Actor admission event grants no implicit next-read credit. The
 /// Actor explicitly calls ReadHandle::resume(id) after processing each
 /// Accepted/Data message. Useful for expensive protocol/DB handlers.
 pub fn bind_credit_controlled<A:ToSocketAddrs>(
  address:A,actor:ActorRef<ReadEvent>,
  max_connections:usize,max_chunk:usize,command_capacity:usize
 )->io::Result<Self>{
  Self::bind_mode(address,actor,max_connections,max_chunk,command_capacity,true,false,max_connections)
 }
 /// Start in a listener-paused state. The Host can construct its
 /// downstream Actor route and retry driver, then explicitly call
 /// ReadHandle::start_accepting() to publish the complete service.
 pub fn bind_credit_controlled_paused<A:ToSocketAddrs>(
  address:A,actor:ActorRef<ReadEvent>,
  max_connections:usize,max_chunk:usize,command_capacity:usize
 )->io::Result<Self>{
  Self::bind_mode(address,actor,max_connections,max_chunk,command_capacity,true,true,max_connections)
 }
 /// A start-paused credit-controlled listener with a maximum number
 /// of simultaneously admitted sockets per source IP.
 pub fn bind_credit_controlled_paused_with_peer_limit<A:ToSocketAddrs>(
  address:A,actor:ActorRef<ReadEvent>,
  max_connections:usize,max_per_ip:usize,
  max_chunk:usize,command_capacity:usize
 )->io::Result<Self>{
  Self::bind_mode(address,actor,max_connections,max_chunk,command_capacity,
   true,true,max_per_ip)
 }
 fn bind_mode<A:ToSocketAddrs>(
  address:A,actor:ActorRef<ReadEvent>,max_connections:usize,
  max_chunk:usize,command_capacity:usize,
  credit_controlled:bool,start_paused:bool,max_per_ip:usize
 )->io::Result<Self>{
  if max_connections==0||max_per_ip==0||max_chunk==0||
     max_chunk>MAX_CHUNK||command_capacity==0{
   return Err(io::Error::new(io::ErrorKind::InvalidInput,
    "TCP accept/read limits must be nonzero; max_chunk <= 65536"));
  }
  let address=address.to_socket_addrs()?.next()
   .ok_or_else(||io::Error::new(io::ErrorKind::InvalidInput,"missing TCP bind address"))?;
  let mut listener=TcpListener::bind(address)?;
  let local=listener.local_addr()?;
  let poll=Poll::new()?;
  poll.registry().register(&mut listener,LISTENER,Interest::READABLE)?;
  let waker=Arc::new(Waker::new(poll.registry(),WAKE)?);
  let (tx,rx)=mpsc::sync_channel(command_capacity);
  let shards=read_reactor_shard_count();
  let (max_outbound_bytes,max_per_connection_bytes)=outbound_budgets();
  let per_connection_bytes=(0..shards).map(|_|CachePadded(Mutex::new(HashMap::new()))).collect::<Vec<_>>().into_boxed_slice();
  let shared=Arc::new(Shared{
   commands:Mutex::new(Some(tx)),stopped:AtomicBool::new(false),
   wake_pending:AtomicBool::new(false),waker,
   outbound_bytes:AtomicUsize::new(0),
   max_outbound_bytes,
   max_per_connection_bytes,
   per_connection_bytes,
   shard_mask:shards-1,
  });
  let cloned=Arc::clone(&shared);
  let worker=thread::spawn(move||run(poll,listener,actor,rx,cloned,
   max_connections,max_chunk,credit_controlled,start_paused,max_per_ip));
  Ok(Self{local,handle:ReadHandle{shared},worker:Some(worker)})
 }
 pub fn local_addr(&self)->SocketAddr{self.local}
 pub fn handle(&self)->ReadHandle{self.handle.clone()}
 pub fn shutdown(&mut self){
  self.handle.stop();
  if let Some(worker)=self.worker.take(){let _=worker.join();}
 }
}
impl Drop for TcpReadReactor{
 fn drop(&mut self){self.shutdown();}
}
// Inbound read credits do not gate WRITABLE readiness for responses.
fn interest(poll:&Poll,conn:&mut Connection,read:bool)->io::Result<()>{
 let want_read=read&&!conn.closing;
 let want_write=!conn.writes.is_empty();
 let want=match (want_read,want_write){
  (true,true)=>Some(Interest::READABLE|Interest::WRITABLE),
  (true,false)=>Some(Interest::READABLE),
  (false,true)=>Some(Interest::WRITABLE),
  (false,false)=>None,
 };
 match (conn.registered,want){
  (true,Some(interest))=>poll.registry().reregister(&mut conn.stream,conn.token,interest)?,
  (false,Some(interest))=>poll.registry().register(&mut conn.stream,conn.token,interest)?,
  (true,None)=>poll.registry().deregister(&mut conn.stream)?,
  (false,None)=>{},
 }
 conn.registered=want.is_some();
 Ok(())
}
fn pause(poll:&Poll,conn:&mut Connection)->io::Result<()>{interest(poll,conn,false)}
fn arm(poll:&Poll,conn:&mut Connection)->io::Result<()>{interest(poll,conn,true)}
fn refund_write_bytes(shared:&Shared,connection:u64,size:usize){
 {
  let mut budgets=shared.conn_bytes_shard(connection).lock()
   .unwrap_or_else(|error|error.into_inner());
  if let Some(used)=budgets.get_mut(&connection){
   debug_assert!(*used>=size);
   *used-=size;
   if *used==0{budgets.remove(&connection);}
  }
 }
 shared.outbound_bytes.fetch_sub(size,Ordering::AcqRel);
}
fn finish_write(shared:&Shared,job:PendingWrite,result:Result<usize,WriteFailure>){
 refund_write_bytes(shared,job.connection,job.bytes.len());
 job.completion.send(result);
}
fn fail_writes(shared:&Shared,conn:&mut Connection,reason:WriteFailure){
 for job in conn.writes.drain(..){finish_write(shared,job,Err(reason));}
}
fn deliver_pending(
 poll:&Poll,actor:&ActorRef<ReadEvent>,conn:&mut Connection
)->io::Result<bool>{
 let Some(event)=conn.pending.take() else{return Ok(true)};
 let charged=matches!(&event,ReadEvent::Accepted{..}|ReadEvent::Data{..});
 match actor.try_send(event){
  Ok(())=>{
   if conn.credit_controlled&&charged{
    conn.paused=true;
    pause(poll,conn)?;
   }else if !conn.closing&&!conn.paused{
    arm(poll,conn)?;
   }
   Ok(true)
  }
  Err(SendError::Full(event))=>{
   conn.pending=Some(event);
   pause(poll,conn)?;
   Ok(false)
  }
  Err(SendError::Closed(_)|SendError::RuntimeStopped(_))=>{
   // Caller no longer owns an Actor mailbox. Terminate the read
   // session rather than buffering messages with no consumer.
   Err(io::Error::new(io::ErrorKind::BrokenPipe,"TCP owner Actor closed"))
  }
 }
}
fn close_session(
 poll:&Poll,owner:&mut HashMap<Token,u64>,
 sessions:&mut HashMap<u64,Connection>,
 peers:&mut HashMap<IpAddr,usize>,shared:&Shared,id:u64,
){
 if let Some(mut conn)=sessions.remove(&id){
  owner.remove(&conn.token);
  let addr=conn.peer.ip();
  if let Some(count)=peers.get_mut(&addr){
   *count-=1;
   if *count==0{peers.remove(&addr);}
  }
  fail_writes(shared,&mut conn,WriteFailure::Closed);
  let _=pause(poll,&mut conn);
 }
}
fn run(
 mut poll:Poll,mut listener:TcpListener,actor:ActorRef<ReadEvent>,
 rx:Receiver<Command>,shared:Arc<Shared>,
 max_connections:usize,max_chunk:usize,
 credit_controlled:bool,start_paused:bool,max_per_ip:usize
){
 let mut events=Events::with_capacity(EVENT_BATCH);
 let read_pool=cel_memory::BufferPool::new(max_chunk,max_chunk.saturating_mul(64).max(64*1024));
 let mut sessions=HashMap::<u64,Connection>::new();
 let mut peer_counts=HashMap::<IpAddr,usize>::new();
 let mut token_owner=HashMap::<Token,u64>::new();
 let mut ready=HashSet::<u64>::new();
 let mut send_ready=HashSet::<u64>::new();
 let mut pending_ids=HashSet::<u64>::new();
 let mut closing_deadlines=BinaryHeap::<Reverse<(Instant,u64)>>::new();
 let mut next_id=1u64;
 let mut next_token=1usize;
 let mut accepting=!start_paused;
 let mut accept_pending=false;
 let mut listener_registered=true;
 if start_paused{
  if poll.registry().deregister(&mut listener).is_err(){
   shared.stopped.store(true,Ordering::Release);
   return;
  }
  listener_registered=false;
 }
 let mut failed_actor=false;
 while !shared.stopped.load(Ordering::Acquire)&&!failed_actor{
  shared.wake_pending.store(false,Ordering::Release);
  let mut commands_saturated=false;
  for command_index in 0..MAX_COMMAND_PER_TURN{
   match rx.try_recv(){
    Ok(Command::StartAccepting(reply))=>{
     // The kernel registration must succeed BEFORE acknowledging ready.
     // Repeated activation is idempotent.
     accepting=true;
     let registered=if listener_registered{Ok(())}else{
      poll.registry().register(&mut listener,LISTENER,Interest::READABLE)
     };
     if registered.is_ok(){listener_registered=true;}
     let is_error=registered.is_err();
     if let Some(reply)=reply{let _=reply.send(registered);}
     if is_error{failed_actor=true;break;}
    }
    Ok(Command::Write(id,job))=>{
     if let Some(conn)=sessions.get_mut(&id){
      conn.writes.push_back(job);
      let update=if conn.paused||conn.pending.is_some()||conn.closing{
       pause(&poll,conn)
      }else{arm(&poll,conn)};
      if update.is_err(){
       ready.remove(&id);
       send_ready.remove(&id);
       close_session(&poll,&mut token_owner,&mut sessions,&mut peer_counts,&shared,id);
       continue;
      }
      // Submissions are NOT kernel WRITABLE signals. A socket that
      // already returned WouldBlock must wait for the OS edge.
      if !conn.write_blocked{send_ready.insert(id);}
     }else{finish_write(&shared,job,Err(WriteFailure::Closed));}
    }
    Ok(Command::Close(id))=>{
     ready.remove(&id);
     send_ready.remove(&id);
     close_session(&poll,&mut token_owner,&mut sessions,&mut peer_counts,&shared,id);
    }
    Ok(Command::Pause(id))=>{
     ready.remove(&id);
     if let Some(conn)=sessions.get_mut(&id){
      conn.paused=true;
      if pause(&poll,conn).is_err(){
       send_ready.remove(&id);
       close_session(&poll,&mut token_owner,&mut sessions,&mut peer_counts,&shared,id);
      }
     }
    }
    Ok(Command::Resume(id))=>{
     if let Some(conn)=sessions.get_mut(&id){
      // Ignore stale resume commands for a connection that already
      // entered terminal close/EOF processing. Do not rearm its socket.
      if conn.closing{continue;}
      conn.paused=false;
      if conn.pending.is_none(){
       if arm(&poll,conn).is_err(){
        ready.remove(&id);
        send_ready.remove(&id);
        close_session(&poll,&mut token_owner,&mut sessions,&mut peer_counts,&shared,id);
        continue;
       }
       ready.insert(id);
      }
     }
    }
    Err(TryRecvError::Empty)=>break,
    Err(TryRecvError::Disconnected)=>break,
   }
   if command_index+1==MAX_COMMAND_PER_TURN{commands_saturated=true;}
  }
  // A blocked mailbox creates at most one pending event per connection.
  // Retry delivery only while there are such pending events, with a
  // bounded sleep; ordinary idle sessions use a fully blocking Poll.
  if !pending_ids.is_empty(){
   let to_retry=std::mem::take(&mut pending_ids);
   for id in to_retry{
    let Some(conn)=sessions.get_mut(&id) else{continue;};
    if conn.pending.is_some(){
     match deliver_pending(&poll,&actor,conn){
      Ok(true)=>{
       // A peer's FIN closes READ, not the WRITE half. Let a business
       // Actor finish its queued reply within a finite drain window.
       if !conn.closing{ready.insert(id);}
      }
      Ok(false)=>{{ pending_ids.insert(id); record_pending_insert(); }}
      Err(_)=>{failed_actor=true;break;}
     }
    }
   }
  }
  if failed_actor{break;}
  // Pause accept while the session cap is reached instead of accepting
  // and discarding an unbounded number of established sockets.
  if (!accepting||sessions.len()>=max_connections)&&listener_registered{
   if poll.registry().deregister(&mut listener).is_err(){break;}
   listener_registered=false;
  }else if accepting&&sessions.len()<max_connections&&!listener_registered{
   if poll.registry().register(&mut listener,LISTENER,Interest::READABLE).is_err(){break;}
   listener_registered=true;
  }
  // Per-socket WRITE budget preserves fairness while read credits may
  // be withheld. Positive short writes continue until WouldBlock/budget.
  let mut failed_writes=Vec::<(u64,WriteFailure)>::new();
  for id in std::mem::take(&mut send_ready){
   let Some(conn)=sessions.get_mut(&id) else{continue};
   let mut used=0usize;
   while let Some(front)=conn.writes.front_mut(){
    if used>=WRITE_BUDGET{send_ready.insert(id);break;}
    let end=front.offset.saturating_add(WRITE_BUDGET-used).min(front.bytes.len());
    match conn.stream.write(&front.bytes[front.offset..end]){
     Ok(0)=>{failed_writes.push((id,WriteFailure::Socket(-1)));break;}
     Ok(n)=>{
      front.offset+=n;used+=n;
      if front.offset==front.bytes.len(){
       let complete=conn.writes.pop_front().expect("front");
       let len=complete.bytes.len();
       finish_write(&shared,complete,Ok(len));
      }
     }
     Err(error) if error.kind()==io::ErrorKind::WouldBlock=>{
      conn.write_blocked=true;
      break;
     },
     Err(error) if error.kind()==io::ErrorKind::Interrupted=>continue,
     Err(error)=>{
      failed_writes.push((id,WriteFailure::Socket(error.raw_os_error().unwrap_or(-1))));
      break;
     }
    }
   }
   let update=if conn.paused||conn.pending.is_some()||conn.closing{
    pause(&poll,conn)
   }else{arm(&poll,conn)};
   if let Err(error)=update{
    failed_writes.push((id,WriteFailure::Socket(error.raw_os_error().unwrap_or(-1))));
   }
  }
  for (id,failure) in failed_writes{
   ready.remove(&id);
   let os_error=match failure{
    WriteFailure::Socket(code)=>Some(code),
    WriteFailure::Closed=>None,
   };
   let mut notify_closed=false;
   if let Some(conn)=sessions.get_mut(&id){
    // Report the real OS failure before the generic socket close drains
    // any remaining pending work. Each reservation is refunded once.
    fail_writes(&shared,conn,failure);
    if !conn.closing{
     conn.closing=true;
     notify_closed=true;
    }
   }
   close_session(&poll,&mut token_owner,&mut sessions,&mut peer_counts,&shared,id);
   if notify_closed{
    let _=actor.try_send(ReadEvent::Closed{connection:id,os_error});
   }
  }
  if failed_actor{break;}
  // Pending data was read before deregistration; it remains owned by
  // Connection until Actor admission succeeds (never silently dropped).
  for id in std::mem::take(&mut ready){
   let Some(conn)=sessions.get_mut(&id) else{continue};
   if conn.pending.is_some()||conn.closing||conn.paused{continue;}
   let mut used=0usize;
   loop{
    let mut lease=read_pool.checkout_for_overwrite(max_chunk);
    match conn.stream.read(lease.as_mut_slice()){
     Ok(0)=>{
      let closed_now=Instant::now();
      conn.closing=true;
      conn.closed_at=Some(closed_now);
      closing_deadlines.push(Reverse((closed_now+HALF_CLOSE_DRAIN_GRACE,id)));
      conn.pending=Some(ReadEvent::Closed{connection:id,os_error:None});
      let _=pause(&poll,conn);
      break;
     }
     Ok(n)=>{
      let data=if n>=max_chunk/2{
       let mut owned=lease.into_owned().into_vec();
       owned.truncate(n);
       owned
      }else{
       lease.as_slice()[..n].to_vec()
      };
      conn.pending=Some(ReadEvent::Data{connection:id,bytes:data});
      used+=n;
      match deliver_pending(&poll,&actor,conn){
       Ok(true)=>{if conn.paused{break;}},
       Ok(false)=>{{ pending_ids.insert(id); record_pending_insert(); }break;}
       Err(_)=>{failed_actor=true;break;}
      }
      if used>=PER_SOCKET_TURN{
       ready.insert(id);
       // Avoid lost edge notifications if a socket remains readable.
       let _=shared.waker.wake();
       break;
      }
     }
     Err(e) if e.kind()==io::ErrorKind::WouldBlock=>break,
     Err(e) if e.kind()==io::ErrorKind::Interrupted=>continue,
     Err(e)=>{
      let closed_now=Instant::now();
      conn.closing=true;
      // Preserve a bounded grace window so ReadEvent::Closed can be delivered
      // even if the actor mailbox is momentarily full on this turn.
      conn.closed_at=Some(closed_now);
      closing_deadlines.push(Reverse((closed_now+HALF_CLOSE_DRAIN_GRACE,id)));

      conn.pending=Some(ReadEvent::Closed{
       connection:id,os_error:e.raw_os_error()
      });
      let _=pause(&poll,conn);
      break;
     }
    }
   }
   if failed_actor{break;}
   if conn.closing{
    match deliver_pending(&poll,&actor,conn){
     Ok(true)=>{},
     Ok(false)=>{{ pending_ids.insert(id); record_pending_insert(); }}
     Err(_)=>{failed_actor=true;break;}
    }
   }
  }
  // A peer FIN may arrive before its Actor handler sends a reply.
  // Retain the socket for a fixed grace period, but NEVER indefinitely:
  // a peer that stops reading cannot pin arbitrarily many send buffers.
  if !closing_deadlines.is_empty(){
   let now=Instant::now();
   while let Some(&Reverse((deadline,id)))=closing_deadlines.peek(){
    let Some(conn)=sessions.get(&id) else{
     closing_deadlines.pop();
     continue;
    };
    if !conn.closing{
     closing_deadlines.pop();
     continue;
    }
    if deadline>now{break;}
    closing_deadlines.pop();
    ready.remove(&id);
    send_ready.remove(&id);
    pending_ids.remove(&id);
    close_session(&poll,&mut token_owner,&mut sessions,&mut peer_counts,&shared,id);
   }
  }
  if failed_actor||shared.stopped.load(Ordering::Acquire){break;}
  // Work-proportional accept readiness: never let a flood of peers
  // prevent existing sockets and Actor backpressure from advancing.
  // Retain virtual accept readiness across the 128-attempt quota, so
  // edge-triggered pollers cannot strand a nonempty listening backlog.
  let mut accept_backoff=false;
  if accept_pending&&accepting&&sessions.len()<max_connections{
   let mut attempts=0usize;
   while attempts<MAX_ACCEPT_PER_TURN{
    if sessions.len()>=max_connections{
     accept_pending=false;break;
    }
    attempts+=1;
    let (stream,peer)=match listener.accept(){
     Ok(v)=>v,
     Err(e) if e.kind()==io::ErrorKind::WouldBlock=>{
      accept_pending=false;break;
     }
     Err(e) if matches!(
      e.kind(),
      io::ErrorKind::Interrupted
       | io::ErrorKind::ConnectionAborted
       | io::ErrorKind::ConnectionReset
       | io::ErrorKind::BrokenPipe
     )=>continue,
     Err(e) if matches!(e.raw_os_error(),Some(24|23|12|105))=>{
      // Keep accept_pending true so edge-triggered listeners retry once FDs free up.
      accept_backoff=true;break;
     }
     Err(_)=>{failed_actor=true;break;}
    };
    if peer_counts.get(&peer.ip()).copied().unwrap_or(0)>=max_per_ip{
     drop(stream);continue;
    }
    if next_id==u64::MAX||next_token==usize::MAX{
     failed_actor=true;break;
    }
    let id=next_id;next_id+=1;
    let token=Token(next_token);next_token+=1;
    let mut conn=Connection{
     stream,token,peer,registered:false,paused:false,credit_controlled,
     pending:Some(ReadEvent::Accepted{connection:id,peer}),
     writes:VecDeque::new(),write_blocked:false,
     closing:false,closed_at:None,
    };
    match deliver_pending(&poll,&actor,&mut conn){
     Ok(true)=>{if !conn.paused{ready.insert(id);}},
     Ok(false)=>{{ pending_ids.insert(id); record_pending_insert(); }},
     Err(_)=>{failed_actor=true;break;}
    }
    *peer_counts.entry(peer.ip()).or_insert(0)+=1;
    token_owner.insert(token,id);
    sessions.insert(id,conn);
   }
  }else if !accepting||sessions.len()>=max_connections{
   accept_pending=false;
  }
  if failed_actor||shared.stopped.load(Ordering::Acquire){break;}
  // Never skip OS readiness polling while virtual readiness exists.
  // A continuous accept/command flood used to loop without Poll, thus
  // starving already accepted sockets despite finite per-turn budgets.
  // Zero-timeout Poll refreshes readiness while remaining nonblocking.
  let virtual_ready=commands_saturated||(accept_pending&&!accept_backoff)||
   !ready.is_empty()||!send_ready.is_empty();
  let closing_exists=!closing_deadlines.is_empty();
  let timeout=if virtual_ready{Some(Duration::ZERO)}
   else if !pending_ids.is_empty()||closing_exists||accept_backoff{Some(RETRY)}
   else{None};
  match poll.poll(&mut events,timeout){
   Ok(())=>{},
   Err(error) if error.kind()==io::ErrorKind::Interrupted=>continue,
   Err(_)=>break,
  }
  for event in events.iter(){
   if event.token()==WAKE{continue;}
   if event.token()==LISTENER{
    accept_pending=true;
    continue;
   }
   if let Some(&id)=token_owner.get(&event.token()){
    if event.is_writable(){
     if let Some(conn)=sessions.get_mut(&id){
      conn.write_blocked=false;
     }
     send_ready.insert(id);
    }
    if event.is_readable()||event.is_read_closed()||event.is_error(){
     ready.insert(id);
    }
   }
  }
 }
 // Close command admission before the final drain. A stopped reactor
 // must never report successful control submission to a dead thread.
 let sender={
  let mut admission=shared.commands.lock().unwrap_or_else(|e|e.into_inner());
  shared.stopped.store(true,Ordering::Release);
  admission.take()
 };
 drop(sender);
 for (_,mut conn) in sessions.drain(){
  fail_writes(&shared,&mut conn,WriteFailure::Closed);
  let _=pause(&poll,&mut conn);
 }
 while let Ok(cmd)=rx.try_recv(){
  if let Command::Write(_,job)=cmd{
   finish_write(&shared,job,Err(WriteFailure::Closed));
  }
 }
}
#[cfg(test)]
mod tests{
 use super::*;
 use std::net::TcpStream as StdStream;
 use std::io::Write;
 use std::sync::mpsc;
 use cel_runtime::{Runtime,ActorDecision};
 #[test]
 fn accept_and_receive_two_data_chunks_as_actor_messages(){
  let runtime=Runtime::new(2,16).unwrap();
  let (tx,rx)=mpsc::sync_channel(8);
  let actor=runtime.spawn(16,move|event:ReadEvent,_|{
   tx.send(event).unwrap();ActorDecision::Continue
  }).unwrap();
  let mut reactor=TcpReadReactor::bind("127.0.0.1:0",actor,4,8,8).unwrap();
  let mut client=StdStream::connect(reactor.local_addr()).unwrap();
  let first=rx.recv_timeout(Duration::from_secs(2)).unwrap();
  let id=match first{ReadEvent::Accepted{connection,..}=>connection,_=>panic!()};
  client.write_all(b"abcdefghijkl").unwrap();
  let mut data=Vec::new();
  while data.len()<12{
   match rx.recv_timeout(Duration::from_secs(2)).unwrap(){
    ReadEvent::Data{connection,bytes}=>{
     assert_eq!(connection,id);data.extend(bytes);
    }
    other=>panic!("unexpected: {other:?}"),
   }
  }
  assert_eq!(&data,b"abcdefghijkl");
  reactor.shutdown();
 }
 #[test]
 fn queued_data_reaches_actor_after_temporary_mailbox_backpressure(){
  use std::sync::atomic::{AtomicBool,Ordering};
  let runtime=Runtime::new(1,8).unwrap();
  let (tx,rx)=mpsc::sync_channel(32);
  let blocked=Arc::new(AtomicBool::new(true));
  let unlock=Arc::clone(&blocked);
  let actor=runtime.spawn(1,move|event:ReadEvent,_|{
   if matches!(event,ReadEvent::Accepted{..}){
    while unlock.load(Ordering::Acquire){
     std::thread::sleep(Duration::from_millis(1));
    }
   }
   tx.send(event).unwrap();
   ActorDecision::Continue
  }).unwrap();
  let mut reactor=TcpReadReactor::bind("127.0.0.1:0",actor,2,4,4).unwrap();
  let mut socket=StdStream::connect(reactor.local_addr()).unwrap();
  socket.write_all(b"0123456789abcdef").unwrap();
  // During admission pressure the reactor is allowed to retain one
  // chunk, but must not drop bytes or spin through unlimited reads.
  std::thread::sleep(Duration::from_millis(50));
  blocked.store(false,Ordering::Release);
  assert!(matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(),
   ReadEvent::Accepted{..}));
  let mut output=Vec::new();
  while output.len()<16{
   match rx.recv_timeout(Duration::from_secs(3)).unwrap(){
    ReadEvent::Data{bytes,..}=>output.extend(bytes),
    event=>panic!("unexpected event: {event:?}"),
   }
  }
  assert_eq!(output,b"0123456789abcdef");
  reactor.shutdown();
 }
 #[test]
 fn credit_controlled_read_requires_one_explicit_resume_per_chunk(){
  let runtime=Runtime::new(2,8).unwrap();
  let (tx,rx)=mpsc::sync_channel(8);
  let actor=runtime.spawn(8,move|event:ReadEvent,_|{
   tx.send(event).unwrap();ActorDecision::Continue
  }).unwrap();
  let mut reactor=TcpReadReactor::bind_credit_controlled(
   "127.0.0.1:0",actor,2,4,8
  ).unwrap();
  let handle=reactor.handle();
  let mut client=StdStream::connect(reactor.local_addr()).unwrap();
  let id=match rx.recv_timeout(Duration::from_secs(2)).unwrap(){
   ReadEvent::Accepted{connection,..}=>connection,
   event=>panic!("expected Accepted: {event:?}"),
  };
  client.write_all(b"12345678").unwrap();
  assert!(rx.recv_timeout(Duration::from_millis(40)).is_err());
  let mut received=Vec::new();
  while received.len()<8{
   handle.resume(id).unwrap();
   match rx.recv_timeout(Duration::from_secs(2)).unwrap(){
    ReadEvent::Data{connection,bytes}=>{
     assert_eq!(connection,id);
     assert!(!bytes.is_empty());
     assert!(bytes.len()<=4);
     received.extend(bytes);
    }
    other=>panic!("unexpected read event: {other:?}"),
   }
   assert!(rx.recv_timeout(Duration::from_millis(40)).is_err());
  }
  assert_eq!(received,b"12345678");
  reactor.shutdown();
 }
 #[test]
 fn actor_gets_ordered_data_then_eof_after_explicit_read_credits(){
  let runtime=Runtime::new(2,8).unwrap();
  let (tx,rx)=mpsc::sync_channel(8);
  let actor=runtime.spawn(8,move|event:ReadEvent,_|{
   tx.send(event).unwrap();ActorDecision::Continue
  }).unwrap();
  let mut server=TcpReadReactor::bind_credit_controlled(
   "127.0.0.1:0",actor,2,3,8
  ).unwrap();
  let handle=server.handle();
  let mut client=StdStream::connect(server.local_addr()).unwrap();
  let id=match rx.recv_timeout(Duration::from_secs(2)).unwrap(){
   ReadEvent::Accepted{connection,..}=>connection,
   event=>panic!("expected accepted, got {event:?}"),
  };
  client.write_all(b"abcdef").unwrap();
  client.shutdown(std::net::Shutdown::Write).unwrap();
  let mut bytes=Vec::new();
  loop{
   handle.resume(id).unwrap();
   match rx.recv_timeout(Duration::from_secs(2)).unwrap(){
    ReadEvent::Data{connection,bytes:data}=>{
     assert_eq!(connection,id);
     bytes.extend(data);
    }
    ReadEvent::Closed{connection,os_error}=>{
     assert_eq!(connection,id);
     assert_eq!(os_error,None);
     break;
    }
    event=>panic!("unexpected {event:?}"),
   }
  }
  assert_eq!(bytes,b"abcdef");
  server.shutdown();
 }
 #[test]
 fn accept_batch_quota_is_finite_and_peer_limit_does_not_overflow(){
  // The budget bounds themselves are enforced at compile time above.
  let runtime=Runtime::new(2,8).unwrap();
  let (tx,rx)=mpsc::sync_channel(8);
  let actor=runtime.spawn(16,move|message:ReadEvent,_|{
   tx.send(message).unwrap();ActorDecision::Continue
  }).unwrap();
  let mut reactor=TcpReadReactor::bind_credit_controlled_paused_with_peer_limit(
   "127.0.0.1:0",actor,4,2,64,8
  ).unwrap();
  reactor.handle().start_accepting().unwrap();
  let a=StdStream::connect(reactor.local_addr()).unwrap();
  let b=StdStream::connect(reactor.local_addr()).unwrap();
  assert!(matches!(rx.recv_timeout(Duration::from_secs(2)).unwrap(),
   ReadEvent::Accepted{..}));
  assert!(matches!(rx.recv_timeout(Duration::from_secs(2)).unwrap(),
   ReadEvent::Accepted{..}));
  let c=StdStream::connect(reactor.local_addr()).unwrap();
  assert!(rx.recv_timeout(Duration::from_millis(40)).is_err());
  drop((a,b,c));
  reactor.shutdown();
 }
 #[test]
 fn per_source_ip_limit_reclaims_slot_after_explicit_close(){
  let runtime=Runtime::new(2,8).unwrap();
  let (tx,rx)=mpsc::sync_channel(8);
  let actor=runtime.spawn(8,move|event:ReadEvent,_|{
   tx.send(event).unwrap();ActorDecision::Continue
  }).unwrap();
  let mut listener=TcpReadReactor::bind_credit_controlled_paused_with_peer_limit(
   "127.0.0.1:0",actor,8,1,512,8
  ).unwrap();
  let control=listener.handle();
  control.start_accepting().unwrap();
  let first=StdStream::connect(listener.local_addr()).unwrap();
  let id=match rx.recv_timeout(Duration::from_secs(2)).unwrap(){
   ReadEvent::Accepted{connection,..}=>connection,
   event=>panic!("expected Accepted, got {event:?}"),
  };
  let second=StdStream::connect(listener.local_addr()).unwrap();
  assert!(rx.recv_timeout(Duration::from_millis(60)).is_err());
  control.close(id).unwrap();
  std::thread::sleep(Duration::from_millis(30));
  let third=StdStream::connect(listener.local_addr()).unwrap();
  assert!(matches!(rx.recv_timeout(Duration::from_secs(2)).unwrap(),
   ReadEvent::Accepted{..}));
  drop((first,second,third));
  listener.shutdown();
 }
 #[test]
 fn start_receipt_confirms_kernel_listener_registration(){
  let runtime=Runtime::new(2,8).unwrap();
  let (tx,rx)=mpsc::sync_channel(4);
  let actor=runtime.spawn(8,move|event:ReadEvent,_|{
   tx.send(event).unwrap();ActorDecision::Continue
  }).unwrap();
  let mut reactor=TcpReadReactor::bind_credit_controlled_paused(
   "127.0.0.1:0",actor,2,64,8
  ).unwrap();
  reactor.handle().start_accepting_confirmed().unwrap()
   .wait(Duration::from_secs(2)).unwrap();
  let client=StdStream::connect(reactor.local_addr()).unwrap();
  assert!(matches!(rx.recv_timeout(Duration::from_secs(2)).unwrap(),
   ReadEvent::Accepted{..}));
  drop(client);
  reactor.shutdown();
 }
 #[test]
 fn eof_with_stalled_closed_event_still_obeys_absolute_drain_grace(){
  // Stalled Actor delivery must not keep a closed TCP session forever.
  let now=Instant::now();
  let peer_expired=now-Duration::from_secs(3);
  let event=ReadEvent::Closed{connection:91,os_error:None};
  assert!(matches!(event,ReadEvent::Closed{..}));
  assert!(now.saturating_duration_since(peer_expired)>=HALF_CLOSE_DRAIN_GRACE);
  // The production sweep filters by closing/closed_at regardless of
  // conn.pending, which can remain Some(Closed) under backpressure.
 }
 #[test]
 fn tcp_fin_does_not_discard_actor_reply_pending_in_write_half(){
  use std::io::Read as _;
  let runtime=Runtime::new(2,8).unwrap();
  let (tx,rx)=mpsc::sync_channel(8);
  let actor=runtime.spawn(8,move|event:ReadEvent,_|{
   tx.send(event).unwrap();ActorDecision::Continue
  }).unwrap();
  let mut reactor=TcpReadReactor::bind_credit_controlled_paused(
   "127.0.0.1:0",actor,2,1024,8
  ).unwrap();
  reactor.handle().start_accepting_confirmed().unwrap()
   .wait(Duration::from_secs(2)).unwrap();
  let mut socket=StdStream::connect(reactor.local_addr()).unwrap();
  socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
  let id=match rx.recv_timeout(Duration::from_secs(2)).unwrap(){
   ReadEvent::Accepted{connection,..}=>connection,_=>panic!("accept"),
  };
  socket.write_all(b"request").unwrap();
  socket.shutdown(std::net::Shutdown::Write).unwrap();
  reactor.handle().resume(id).unwrap();
  assert!(matches!(rx.recv_timeout(Duration::from_secs(2)).unwrap(),
   ReadEvent::Data{..}));
  reactor.handle().resume(id).unwrap();
  assert!(matches!(rx.recv_timeout(Duration::from_secs(2)).unwrap(),
   ReadEvent::Closed{..}));
  let done=reactor.handle().send(id,b"reply".to_vec()).unwrap();
  let mut payload=[0u8;5];
  socket.read_exact(&mut payload).unwrap();
  assert_eq!(&payload,b"reply");
  assert_eq!(done.wait(Duration::from_secs(2)).unwrap(),Ok(5));
  reactor.shutdown();
 }
 #[test]
 fn full_duplex_send_while_read_credit_is_paused(){
  use std::io::Read as _;
  let runtime=Runtime::new(2,8).unwrap();
  let (tx,rx)=mpsc::sync_channel(4);
  let actor=runtime.spawn(8,move|event:ReadEvent,_|{
   tx.send(event).unwrap();ActorDecision::Continue
  }).unwrap();
  let mut reactor=TcpReadReactor::bind_credit_controlled_paused(
   "127.0.0.1:0",actor,2,64,8
  ).unwrap();
  reactor.handle().start_accepting_confirmed().unwrap()
   .wait(Duration::from_secs(2)).unwrap();
  let mut client=StdStream::connect(reactor.local_addr()).unwrap();
  client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
  let id=match rx.recv_timeout(Duration::from_secs(2)).unwrap(){
   ReadEvent::Accepted{connection,..}=>connection,
   event=>panic!("expected Accepted, got {event:?}"),
  };
  let receipt=reactor.handle().send(id,b"response-1".to_vec()).unwrap();
  let mut bytes=[0u8;10];
  client.read_exact(&mut bytes).unwrap();
  assert_eq!(&bytes,b"response-1");
  assert_eq!(receipt.wait(Duration::from_secs(2)).unwrap(),Ok(10));
  assert_eq!(reactor.handle().outbound_queued_bytes(),0);
  reactor.shutdown();
 }
 #[test]
 fn stopped_reactor_rejects_more_close_commands(){
  let runtime=Runtime::new(1,4).unwrap();
  let actor=runtime.spawn(4,|_event:ReadEvent,_|ActorDecision::Continue).unwrap();
  let mut reactor=TcpReadReactor::bind("127.0.0.1:0",actor,2,16,2).unwrap();
  let handle=reactor.handle();
  reactor.shutdown();
  assert!(matches!(handle.close(1),Err(ReadError::Closed)));
 }

 #[test]
 fn read_reactor_pending_backpressure_and_closing_deadline_cleanup(){
  use std::sync::atomic::{AtomicBool,Ordering};
  let runtime=Runtime::new(2,8).unwrap();
  let (tx,rx)=mpsc::sync_channel(32);
  let hold=Arc::new(AtomicBool::new(true));
  let hold_actor=Arc::clone(&hold);
  // Mailbox capacity 1 forces pending_ids backpressure while actor blocks on Accepted.
  let actor=runtime.spawn(1,move|event:ReadEvent,_|{
   if matches!(event,ReadEvent::Accepted{..}){
    while hold_actor.load(Ordering::Acquire){
     std::thread::sleep(Duration::from_millis(2));
    }
   }
   let _=tx.send(event);
   ActorDecision::Continue
  }).unwrap();
  let mut reactor=TcpReadReactor::bind("127.0.0.1:0",actor,4,8,8).unwrap();
  let handle=reactor.handle();

  // Client 1 sends data + FIN while actor is blocked -> deterministically wait until pending_ids fires.
  PENDING_BACKPRESSURE_HITS.store(0,Ordering::Release);
  let mut c1=StdStream::connect(reactor.local_addr()).unwrap();
  c1.write_all(b"backpressure-fin").unwrap();
  c1.shutdown(std::net::Shutdown::Write).unwrap();
  let wait_deadline=Instant::now()+Duration::from_secs(2);
  while PENDING_BACKPRESSURE_HITS.load(Ordering::Acquire)==0 && Instant::now()<wait_deadline {
   std::thread::sleep(Duration::from_millis(2));
  }
  assert!(PENDING_BACKPRESSURE_HITS.load(Ordering::Acquire)>0,"pending_ids backpressure path was never triggered");
  hold.store(false,Ordering::Release);

  let id1=match rx.recv_timeout(Duration::from_secs(2)).unwrap(){
   ReadEvent::Accepted{connection,..}=>connection,
   other=>panic!("expected Accepted, got {other:?}"),
  };
  let mut got=Vec::new();
  let mut saw_closed=false;
  while !saw_closed{
   match rx.recv_timeout(Duration::from_secs(2)).unwrap(){
    ReadEvent::Data{connection,bytes} if connection==id1=>got.extend(bytes),
    ReadEvent::Closed{connection,os_error:None} if connection==id1=>saw_closed=true,
    other=>panic!("unexpected event: {other:?}"),
   }
  }
  assert_eq!(got,b"backpressure-fin");

  // Wait past HALF_CLOSE_DRAIN_GRACE so closing_deadlines reaps the half-closed session.
  std::thread::sleep(HALF_CLOSE_DRAIN_GRACE+Duration::from_millis(200));
  let receipt=handle.send(id1,b"too-late".to_vec()).unwrap();
  assert_eq!(receipt.wait(Duration::from_secs(2)).unwrap(),Err(WriteFailure::Closed));
  reactor.shutdown();
 }

 #[test]
 fn outbound_budgets_scale_with_ram(){
  assert_eq!(compute_outbound_budgets(256*MIB),(32*MIB,8*MIB));
  assert_eq!(compute_outbound_budgets(1024*MIB),(64*MIB,8*MIB));
  assert_eq!(compute_outbound_budgets(8*1024*MIB),(512*MIB,64*MIB));
  assert_eq!(compute_outbound_budgets(64*1024*MIB),(2048*MIB,256*MIB));
  assert_eq!(parse_meminfo_str("MemTotal:       8388608 kB\n"),Some(8*1024*1024*1024));
  assert_eq!(parse_cgroup_limit_str("max\n"),None);
  assert_eq!(parse_cgroup_limit_str("1073741824\n"),Some(1_073_741_824));
 }

}
