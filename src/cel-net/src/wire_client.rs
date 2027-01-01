//! Shared Mio-driven TCP client reactor pool for versioned Actor Wire RPC.
//! Many WireClient connections share a core-scaled pool of nonblocking poll
//! threads (no per-client OS thread and no per-call blocking Actor mailbox send).
//! Socket completion is not a durable acknowledgement or a guarantee of effect idempotency.
use std::collections::{HashMap,HashSet,VecDeque};
use std::io::{self,Read,Write};
use std::net::{SocketAddr,ToSocketAddrs};
use std::sync::{Arc,Mutex,OnceLock,mpsc::{self,Receiver,Sender,SyncSender,TrySendError,TryRecvError}};
use std::sync::atomic::{AtomicBool,AtomicU64,AtomicUsize,Ordering};
use std::thread;
use std::time::{Duration,Instant};
use mio::{Events,Interest,Poll,Token,Waker};
use mio::net::TcpStream;
use cel_wire::WireEnvelope;
use crate::wire_frames;
use crate::wire_calls::{WireCallBook,CallReceipt,CallError};
use crate::wire_replies::ReplyDecoder;

const WAKE:Token=Token(0);
const READ_CHUNK:usize=16*1024;
const IO_BUDGET:usize=256*1024;
const MAX_COMMAND_PER_TURN:usize=256;
const MAX_REQUEST:usize=cel_wire::MAX_FRAME+4;

#[derive(Clone,Copy,Debug)]
pub struct ClientLimits{
 pub max_pending_calls:usize,
 pub command_capacity:usize,
 pub max_queued_write_bytes:usize,
 pub connect_timeout:Duration,
 /// Maximum absolute age of a partially received Wire reply.
 /// Byte trickling does not refresh this deadline.
 pub partial_reply_timeout:Duration,
 /// Maximum absolute age of a partially transmitted request/notify frame.
 /// Expiry closes this socket; dropping only its tail breaks TCP framing.
 pub partial_write_timeout:Duration,
 /// Maximum time pending outbound bytes can make NO socket progress.
 /// Covers never-written notify frames without an RPC deadline.
 pub write_stall_timeout:Duration,
 pub allow_unauthenticated_remote:bool,
}
impl Default for ClientLimits{
 fn default()->Self{Self{
  max_pending_calls:1024,command_capacity:1024,
  max_queued_write_bytes:16*1024*1024,
  connect_timeout:Duration::from_secs(5),
  partial_reply_timeout:Duration::from_secs(10),
  partial_write_timeout:Duration::from_secs(30),
  write_stall_timeout:Duration::from_secs(30),
  allow_unauthenticated_remote:false,
 }}
}
#[derive(Debug)]
pub enum ClientError{
 Closed,Full,WriteBudget,Protocol(wire_frames::Error),
 Call(CallError),Io(io::Error),
}
struct SendCommand{
 bytes:Vec<u8>,
 offset:usize,
 request_id:Option<u128>,
}

struct ReactorShard{
 waker:Arc<Waker>,
 wake_pending:AtomicBool,
 control_tx:Mutex<Sender<ControlCmd>>,
 dirty_clients:Mutex<Vec<u64>>,
}
impl ReactorShard{
 fn wake(&self)->io::Result<()>{
  if !self.wake_pending.swap(true,Ordering::AcqRel){
   self.waker.wake()?;
  }
  Ok(())
 }
 fn mark_dirty(&self,id:u64)->io::Result<()>{
  {
   let mut q=self.dirty_clients.lock().unwrap_or_else(|e|e.into_inner());
   q.push(id);
  }
  self.wake()
 }
}

enum ControlCmd{
 Add(u64,Box<ClientConn>),
 Remove(u64,SyncSender<()>),
}

struct WireClientPool{
 shards:Vec<Arc<ReactorShard>>,
 next_id:AtomicU64,
}
impl WireClientPool{
 fn global()->io::Result<&'static Self>{
  static POOL:OnceLock<Result<WireClientPool,String>>=OnceLock::new();
  let res=POOL.get_or_init(||{
   let count=cel_memory::topology::scheduler_count().max(1);
   let mut shards=Vec::with_capacity(count);
   for i in 0..count{
    let poll=Poll::new().map_err(|e|e.to_string())?;
    let waker=Arc::new(Waker::new(poll.registry(),WAKE).map_err(|e|e.to_string())?);
    let (control_tx,control_rx)=mpsc::channel();
    let shard=Arc::new(ReactorShard{
     waker,
     wake_pending:AtomicBool::new(false),
     control_tx:Mutex::new(control_tx),
     dirty_clients:Mutex::new(Vec::new()),
    });
    let worker_shard=Arc::clone(&shard);
    thread::Builder::new()
     .name(format!("cel-wire-client-{i}"))
     .stack_size(cel_memory::topology::AUX_THREAD_STACK_BYTES)
     .spawn(move||run_shard(poll,control_rx,worker_shard))
     .map_err(|e|e.to_string())?;
    shards.push(shard);
   }
   Ok(Self{shards,next_id:AtomicU64::new(1)})
  });
  match res{
   Ok(pool)=>Ok(pool),
   Err(msg)=>Err(io::Error::other(msg.clone())),
  }
 }
 fn alloc(&self)->(u64,Arc<ReactorShard>){
  let id=self.next_id.fetch_add(1,Ordering::Relaxed);
  let idx=(id as usize)%self.shards.len();
  (id,Arc::clone(&self.shards[idx]))
 }
}

struct Shared{
 client_id:u64,
 shard:Arc<ReactorShard>,
 dirty:AtomicBool,
 commands:Mutex<Option<SyncSender<SendCommand>>>,
 stopped:AtomicBool,
 outstanding_bytes:AtomicUsize,
 prune_epoch:AtomicU64,
 limit_bytes:usize,
 book:Arc<WireCallBook>,
}
impl Shared{
 fn notify_reactor(&self)->io::Result<()>{
  if !self.dirty.swap(true,Ordering::AcqRel){
   self.shard.mark_dirty(self.client_id)?;
  }
  Ok(())
 }
}

#[derive(Clone)]
pub struct ClientHandle{shared:Arc<Shared>}
impl ClientHandle{
 /// Nonblocking Actor-facing request; returns a request-correlated future
 /// receipt. Never wait on it from an Actor scheduler worker.
 pub fn call(
  &self,mut envelope:WireEnvelope,timeout:Duration
 )->Result<CallReceipt,ClientError>{
  let receipt=self.shared.book.register(
   envelope.actor_type_id,envelope.schema_version,Instant::now(),timeout
  ).map_err(ClientError::Call)?;
  // Never create a strong ClientHandle -> Receipt -> ClientHandle cycle.
  // A dropped caller receipt abandons its CallBook slot and triggers
  // the existing coalesced unsent-queue cleanup on the shared I/O worker.
  let shared=Arc::downgrade(&self.shared);
  let receipt=receipt.with_drop_hook(move||{
   if let Some(shared)=shared.upgrade(){
    shared.prune_epoch.fetch_add(1,Ordering::Release);
    let _=shared.notify_reactor();
   }
  });
  envelope.request_id=receipt.request_id;
  let bytes=match wire_frames::encode(&envelope){
   Ok(bytes)=>bytes,
   Err(error)=>{
    self.shared.book.cancel(receipt.request_id);
    return Err(ClientError::Protocol(error));
   }
  };
  if let Err(error)=self.enqueue(bytes,Some(receipt.request_id)){
   self.shared.book.cancel(receipt.request_id);
   return Err(error);
  }
  Ok(receipt)
 }
 /// Fire-and-forget canonical Wire message. The request ID is always
 /// forced to zero and no pending CallBook slot or response is created.
 /// Enqueue success is NOT a remote execution acknowledgment.
 pub fn notify(&self,mut envelope:WireEnvelope)->Result<(),ClientError>{
  envelope.request_id=0;
  let bytes=wire_frames::encode(&envelope).map_err(ClientError::Protocol)?;
  self.enqueue(bytes,None)
 }
 /// Common finite, nonblocking outbound admission for calls and events.
 fn enqueue(&self,bytes:Vec<u8>,request_id:Option<u128>)->Result<(),ClientError>{
  if bytes.is_empty()||bytes.len()>MAX_REQUEST{
   return Err(ClientError::WriteBudget);
  }
  let size=bytes.len();
  if self.shared.outstanding_bytes.try_update(
   Ordering::AcqRel,Ordering::Acquire,
   |used|used.checked_add(size).filter(|n|*n<=self.shared.limit_bytes)
  ).is_err(){
   return Err(ClientError::WriteBudget);
  }
  let result={
   let guard=self.shared.commands.lock().unwrap_or_else(|e|e.into_inner());
   if self.shared.stopped.load(Ordering::Acquire){
    Err(ClientError::Closed)
   }else{
    match guard.as_ref(){
     Some(sender)=>match sender.try_send(SendCommand{bytes,offset:0,request_id}){
      Ok(())=>Ok(()),
      Err(TrySendError::Full(_))=>Err(ClientError::Full),
      Err(TrySendError::Disconnected(_))=>Err(ClientError::Closed),
     },
     None=>Err(ClientError::Closed),
    }
   }
  };
  match result{
   Ok(())=>{
    if self.shared.notify_reactor().is_err(){
     self.shared.stopped.store(true,Ordering::Release);
    }
    Ok(())
   }
   Err(error)=>{
    self.shared.outstanding_bytes.fetch_sub(size,Ordering::AcqRel);
    Err(error)
   }
  }
 }
 /// Cancel a pending local RPC receipt and prompt the worker to
 /// skip its wire frame if no byte has yet been written. An already
 /// partially transmitted request MUST finish to preserve framing.
 /// Cancellation does not revoke a remote effect.
 pub fn cancel(&self,request_id:u128)->bool{
  let removed=self.shared.book.cancel(request_id);
  if removed{
   self.shared.prune_epoch.fetch_add(1,Ordering::Release);
   let _=self.shared.notify_reactor();
  }
  removed
 }
 pub fn pending_calls(&self)->usize{self.shared.book.pending()}
 pub fn pending_write_bytes(&self)->usize{
  self.shared.outstanding_bytes.load(Ordering::Acquire)
 }
 pub fn stop(&self){
  let sender={
   let mut commands=self.shared.commands.lock().unwrap_or_else(|e|e.into_inner());
   self.shared.stopped.store(true,Ordering::Release);
   commands.take()
  };
  drop(sender);
  let _=self.shared.notify_reactor();
 }
 pub fn is_stopped(&self)->bool{self.shared.stopped.load(Ordering::Acquire)}
}

pub struct WireClient{
 handle:ClientHandle,
 removed:bool,
}
impl WireClient{
 /// Connection setup is a bounded HOST operation. Once connected, all
 /// calls and socket reads/writes are driven by a shared core-scaled Mio reactor pool.
 pub fn connect<A:ToSocketAddrs>(address:A,limits:ClientLimits)->io::Result<Self>{
  if limits.max_pending_calls==0||limits.command_capacity==0||
   limits.max_queued_write_bytes==0||limits.connect_timeout.is_zero()||
    limits.partial_reply_timeout.is_zero()||limits.partial_write_timeout.is_zero()||
    limits.write_stall_timeout.is_zero(){
   return Err(io::Error::new(io::ErrorKind::InvalidInput,"invalid RPC client limits"));
  }
  let addr:SocketAddr=address.to_socket_addrs()?.next().ok_or_else(||
   io::Error::new(io::ErrorKind::InvalidInput,"RPC endpoint has no address")
  )?;
  if !addr.ip().is_loopback()&&!limits.allow_unauthenticated_remote{
   return Err(io::Error::new(io::ErrorKind::PermissionDenied,
    "plaintext Wire RPC is loopback-only without unsafe remote opt-in"));
  }
  let pool=WireClientPool::global()?;
  let (client_id,shard)=pool.alloc();
  let socket=TcpStream::connect(addr)?;
  let (commands,rx)=mpsc::sync_channel(limits.command_capacity);
  let (ready_tx,ready_rx)=mpsc::sync_channel(1);
  let book=Arc::new(WireCallBook::new(limits.max_pending_calls)
   .map_err(|_|io::Error::new(io::ErrorKind::InvalidInput,"invalid call capacity"))?);
  let shared=Arc::new(Shared{
   client_id,
   shard:Arc::clone(&shard),
   dirty:AtomicBool::new(false),
   commands:Mutex::new(Some(commands)),
   stopped:AtomicBool::new(false),
   outstanding_bytes:AtomicUsize::new(0),
   prune_epoch:AtomicU64::new(0),
   limit_bytes:limits.max_queued_write_bytes,
   book,
  });
  let conn=Box::new(ClientConn{
   socket,
   rx,
   shared:Arc::clone(&shared),
   ready_tx:Some(ready_tx),
   connect_timeout:limits.connect_timeout,
   partial_reply_timeout:limits.partial_reply_timeout,
   partial_write_timeout:limits.partial_write_timeout,
   write_stall_timeout:limits.write_stall_timeout,
   pending:VecDeque::new(),
   decoder:ReplyDecoder::new(),
   partial_reply_started:None,
   partial_write_started:None,
   stalled_write_started:None,
   connected:false,
   writable:true,
   started:Instant::now(),
   fatal:false,
   read_ready:false,
   write_ready:false,
   write_blocked:false,
   last_prune_epoch:0,
   virtual_ready:false,
  });
  {
   let tx=shard.control_tx.lock().unwrap_or_else(|e|e.into_inner());
   tx.send(ControlCmd::Add(client_id,conn))
    .map_err(|_|io::Error::new(io::ErrorKind::BrokenPipe,"RPC reactor shard stopped"))?;
  }
  let _=shard.wake();
  let mut client=Self{
   handle:ClientHandle{shared},
   removed:false,
  };
  match ready_rx.recv_timeout(limits.connect_timeout){
   Ok(Ok(()))=>Ok(client),
   Ok(Err(error))=>{
    client.shutdown();Err(error)
   }
   Err(mpsc::RecvTimeoutError::Timeout)=>{
    client.shutdown();
    Err(io::Error::new(io::ErrorKind::TimedOut,"RPC TCP connect deadline"))
   }
   Err(mpsc::RecvTimeoutError::Disconnected)=>{
    client.shutdown();
    Err(io::Error::new(io::ErrorKind::BrokenPipe,"RPC connect worker exited"))
   }
  }
 }
 pub fn handle(&self)->ClientHandle{self.handle.clone()}
 pub fn pending_calls(&self)->usize{self.handle.pending_calls()}
 pub fn shutdown(&mut self){
  self.handle.stop();
  if !self.removed{
   self.removed=true;
   let (ack_tx,ack_rx)=mpsc::sync_channel(1);
   let sent={
    let tx=self.handle.shared.shard.control_tx.lock().unwrap_or_else(|e|e.into_inner());
    tx.send(ControlCmd::Remove(self.handle.shared.client_id,ack_tx)).is_ok()
   };
   if sent{
    let _=self.handle.shared.shard.wake();
    let _=ack_rx.recv();
   }
  }
  self.handle.shared.book.close();
 }
}
impl Drop for WireClient{
 fn drop(&mut self){self.shutdown();}
}

fn discard(shared:&Shared,command:SendCommand){
 shared.outstanding_bytes.fetch_sub(command.bytes.len(),Ordering::AcqRel);
}
/// Drop cancelled/expired UNSENT frames anywhere in the FIFO, without
/// waiting for a blocked partially transmitted front frame. Do not
/// truncate a frame after even one byte has reached the TCP stream.
fn prune_unsent(
 shared:&Shared,pending:&mut VecDeque<SendCommand>,now:Instant
)->usize{
 let mut removed=0usize;
 pending.retain(|cmd|{
  let obsolete=cmd.offset==0&&cmd.request_id.is_some_and(|id|
   !shared.book.is_live(id,now)
  );
  if obsolete{
   shared.outstanding_bytes.fetch_sub(cmd.bytes.len(),Ordering::AcqRel);
   removed+=1;
  }
  !obsolete
 });
 removed
}
/// One per-connection no-progress deadline, armed for pending outbound bytes.
/// Extra queue arrivals cannot refresh it; actual write progress can.
fn update_write_stall_clock(
 has_pending:bool,made_progress:bool,started:&mut Option<Instant>,now:Instant
){
 if !has_pending{*started=None;}
 else if made_progress||started.is_none(){*started=Some(now);}
}
/// Remember first partial write, never refresh it on trickled progress.
/// Completing a frame resets the clock for the next frame.
fn update_partial_write_clock(
 incomplete:bool,started:&mut Option<Instant>,now:Instant
){
 if incomplete{started.get_or_insert(now);}
 else{*started=None;}
}
fn partial_deadline_delay(
 started:Option<Instant>,now:Instant,limit:Duration
)->Option<Duration>{
 started.map(|since|limit.saturating_sub(now.saturating_duration_since(since)))
}
/// A complete frame clears a partial deadline; if the same read also
/// begins the NEXT frame, that next frame receives its OWN absolute clock.
fn update_partial_reply_clock(
 decoder:&ReplyDecoder,completed:usize,started:&mut Option<Instant>,now:Instant
){
 if decoder.is_idle(){*started=None;}
 else if completed>0||started.is_none(){*started=Some(now);}
}

struct ClientConn{
 socket:TcpStream,
 rx:Receiver<SendCommand>,
 shared:Arc<Shared>,
 ready_tx:Option<SyncSender<io::Result<()>>>,
 connect_timeout:Duration,
 partial_reply_timeout:Duration,
 partial_write_timeout:Duration,
 write_stall_timeout:Duration,
 pending:VecDeque<SendCommand>,
 decoder:ReplyDecoder,
 partial_reply_started:Option<Instant>,
 partial_write_started:Option<Instant>,
 stalled_write_started:Option<Instant>,
 connected:bool,
 writable:bool,
 started:Instant,
 fatal:bool,
 read_ready:bool,
 write_ready:bool,
 write_blocked:bool,
 last_prune_epoch:u64,
 virtual_ready:bool,
}

impl ClientConn{
 fn next_delay(&self,now:Instant)->Option<Duration>{
  if self.virtual_ready{
   return Some(Duration::ZERO);
  }
  if !self.connected{
   return Some(self.connect_timeout.saturating_sub(self.started.elapsed()));
  }
  let call_delay=self.shared.book.next_deadline()
   .map(|deadline|deadline.saturating_duration_since(now));
  let reply_delay=partial_deadline_delay(
   self.partial_reply_started,now,self.partial_reply_timeout
  );
  let write_delay=partial_deadline_delay(
   self.partial_write_started,now,self.partial_write_timeout
  );
  let stall_delay=partial_deadline_delay(
   self.stalled_write_started,now,self.write_stall_timeout
  );
  [call_delay,reply_delay,write_delay,stall_delay]
   .into_iter().flatten().min()
 }

 /// Returns false when this connection has terminated and must be removed.
 fn step(&mut self,poll:&Poll,token:Token)->bool{
  if self.shared.stopped.load(Ordering::Acquire)||self.fatal{
   return false;
  }
  if !self.connected&&self.started.elapsed()>=self.connect_timeout{
   if let Some(tx)=self.ready_tx.take(){
    let _=tx.send(Err(io::Error::new(
     io::ErrorKind::TimedOut,"RPC TCP connection did not finish"
    )));
   }
   return false;
  }
  let now=Instant::now();
  if partial_deadline_delay(self.partial_reply_started,now,self.partial_reply_timeout)
   .is_some_and(|delay|delay.is_zero())||
   partial_deadline_delay(self.partial_write_started,now,self.partial_write_timeout)
   .is_some_and(|delay|delay.is_zero())||
   partial_deadline_delay(self.stalled_write_started,now,self.write_stall_timeout)
   .is_some_and(|delay|delay.is_zero())
  {
   return false;
  }
  if self.shared.book.expire(now)>0{
   self.shared.prune_epoch.fetch_add(1,Ordering::Release);
  }
  let prune_epoch=self.shared.prune_epoch.load(Ordering::Acquire);
  if prune_epoch!=self.last_prune_epoch{
   prune_unsent(&self.shared,&mut self.pending,now);
   self.last_prune_epoch=prune_epoch;
   if self.pending.is_empty(){
    self.write_ready=false;
    self.write_blocked=false;
    self.stalled_write_started=None;
   }
  }
  let mut command_backlog=false;
  for index in 0..MAX_COMMAND_PER_TURN{
   match self.rx.try_recv(){
    Ok(command)=>{
     if command.offset==0&&command.request_id.is_some_and(|id|
      !self.shared.book.is_live(id,Instant::now())
     ){
      discard(&self.shared,command);
      continue;
     }
     self.pending.push_back(command);
     update_write_stall_clock(true,false,&mut self.stalled_write_started,Instant::now());
     if !self.write_blocked{self.write_ready=true;}
     if index+1==MAX_COMMAND_PER_TURN{command_backlog=true;}
    }
    Err(TryRecvError::Empty|TryRecvError::Disconnected)=>break,
   }
  }
  let want_writable=!self.pending.is_empty();
  if self.connected&&self.writable!=want_writable{
   self.writable=want_writable;
   let interest=if self.writable{Interest::READABLE|Interest::WRITABLE}
    else{Interest::READABLE};
   if poll.registry().reregister(&mut self.socket,token,interest).is_err(){
    return false;
   }
  }
  if self.connected&&self.write_ready{
   let mut bytes_written=0usize;
   loop{
    if bytes_written>=IO_BUDGET{break;}
    let Some(front)=self.pending.front() else{break};
    if front.offset==0&&front.request_id.is_some_and(|id|
     !self.shared.book.is_live(id,Instant::now())
    ){
     discard(&self.shared,self.pending.pop_front().expect("front exists"));
     update_write_stall_clock(!self.pending.is_empty(),true,
      &mut self.stalled_write_started,Instant::now());
     continue;
    }
    let front=self.pending.front_mut().expect("front exists");
    let end=front.offset.saturating_add(IO_BUDGET-bytes_written)
     .min(front.bytes.len());
    match self.socket.write(&front.bytes[front.offset..end]){
     Ok(0)=>{self.fatal=true;break;}
     Ok(n)=>{
      front.offset+=n;bytes_written+=n;
      let incomplete=front.offset<front.bytes.len();
      update_partial_write_clock(incomplete,&mut self.partial_write_started,Instant::now());
      if !incomplete{
       discard(&self.shared,self.pending.pop_front().expect("pending write"));
      }
      update_write_stall_clock(!self.pending.is_empty(),true,
       &mut self.stalled_write_started,Instant::now());
     }
     Err(error) if error.kind()==io::ErrorKind::WouldBlock=>{
      self.write_blocked=true;
      self.write_ready=false;break;
     }
     Err(error) if error.kind()==io::ErrorKind::Interrupted=>continue,
     Err(_)=>{self.fatal=true;break;}
    }
   }
   if bytes_written<IO_BUDGET&&self.pending.is_empty(){self.write_ready=false;}
  }
  if self.fatal{return false;}
  if self.connected&&self.read_ready{
   let mut used=0usize;
   let mut buffer=[0u8;READ_CHUNK];
   loop{
    if used>=IO_BUDGET{break;}
    match self.socket.read(&mut buffer){
     Ok(0)=>{self.fatal=true;break;}
     Ok(n)=>{
      used+=n;
      match self.decoder.feed(&buffer[..n]){
       Ok(replies)=>{
        update_partial_reply_clock(
         &self.decoder,replies.len(),&mut self.partial_reply_started,Instant::now()
        );
        for reply in replies{
         match self.shared.book.complete(reply,Instant::now()){
          Ok(())|Err(CallError::UnknownRequest)|Err(CallError::Expired)=>{},
          Err(CallError::WrongActor|CallError::WrongSchema)=>{self.fatal=true;break;}
          Err(_)=>{self.fatal=true;break;}
         }
        }
        if self.fatal{break;}
       }
       Err(_)=>{self.fatal=true;break;}
      }
     }
     Err(error) if error.kind()==io::ErrorKind::WouldBlock=>{
      self.read_ready=false;break;
     }
     Err(error) if error.kind()==io::ErrorKind::Interrupted=>continue,
     Err(_)=>{self.fatal=true;break;}
    }
   }
  }
  if self.fatal||self.shared.stopped.load(Ordering::Acquire){
   return false;
  }
  self.virtual_ready=command_backlog||(self.connected&&self.read_ready)||
   (self.connected&&self.write_ready&&!self.pending.is_empty());
  true
 }

 fn teardown(mut self,poll:&Poll){
  let _=poll.registry().deregister(&mut self.socket);
  let sender={
   let mut admission=self.shared.commands.lock().unwrap_or_else(|e|e.into_inner());
   self.shared.stopped.store(true,Ordering::Release);
   admission.take()
  };
  drop(sender);
  while let Some(command)=self.pending.pop_front(){discard(&self.shared,command);}
  while let Ok(command)=self.rx.try_recv(){discard(&self.shared,command);}
  self.shared.book.close();
 }
}

fn schedule_deadline_entry(
 id:u64,
 at:Instant,
 deadlines:&mut std::collections::BTreeSet<(Instant,u64)>,
 sched:&mut HashMap<u64,Instant>,
){
 if sched.get(&id).copied()!=Some(at){
  if let Some(old)=sched.insert(id,at){
   deadlines.remove(&(old,id));
  }
  deadlines.insert((at,id));
 }
}

fn cancel_deadline_entry(
 id:u64,
 deadlines:&mut std::collections::BTreeSet<(Instant,u64)>,
 sched:&mut HashMap<u64,Instant>,
){
 if let Some(old)=sched.remove(&id){
  deadlines.remove(&(old,id));
 }
}

fn run_shard(mut poll:Poll,control_rx:Receiver<ControlCmd>,shard:Arc<ReactorShard>){
 use std::collections::BTreeSet;
 let mut events=Events::with_capacity(256);
 let mut clients=HashMap::<u64,ClientConn>::new();
 let mut active=HashSet::<u64>::new();
 let mut virtual_ready_set=HashSet::<u64>::new();
 let mut deadlines=BTreeSet::<(Instant,u64)>::new();
 let mut scheduled_deadline=HashMap::<u64,Instant>::new();
 let refresh_schedule=|id:u64,conn:&ClientConn,now:Instant,vset:&mut HashSet<u64>,dset:&mut BTreeSet<(Instant,u64)>,sched:&mut HashMap<u64,Instant>|{
  if conn.virtual_ready{vset.insert(id);}else{vset.remove(&id);}
  match conn.next_delay(now){
   Some(delay)=>{
    let at=now+delay;
    schedule_deadline_entry(id,at,dset,sched);
   }
   None=>{cancel_deadline_entry(id,dset,sched);}
  }
 };
 loop{
  shard.wake_pending.store(false,Ordering::Release);
  while let Ok(cmd)=control_rx.try_recv(){
   match cmd{
    ControlCmd::Add(id,mut conn)=>{
     let token=Token(id as usize);
     if let Err(err)=poll.registry().register(
      &mut conn.socket,token,Interest::READABLE|Interest::WRITABLE
     ){
      if let Some(tx)=conn.ready_tx.take(){let _=tx.send(Err(err));}
      conn.teardown(&poll);
     }else{
      clients.insert(id,*conn);
      active.insert(id);
     }
    }
    ControlCmd::Remove(id,ack)=>{
     active.remove(&id);
     virtual_ready_set.remove(&id);
     cancel_deadline_entry(id,&mut deadlines,&mut scheduled_deadline);
     if let Some(conn)=clients.remove(&id){
      conn.teardown(&poll);
     }
     let _=ack.send(());
    }
   }
  }
  {
   let mut dirty=shard.dirty_clients.lock().unwrap_or_else(|e|e.into_inner());
   for id in dirty.drain(..){
    if let Some(conn)=clients.get(&id){
     conn.shared.dirty.store(false,Ordering::Release);
     active.insert(id);
    }
   }
  }
  let now=Instant::now();
  for id in virtual_ready_set.drain(){
   if clients.contains_key(&id){
    active.insert(id);
   }
  }
  while let Some(&(at,id))=deadlines.first(){
   if !clients.contains_key(&id){
    deadlines.pop_first();
    scheduled_deadline.remove(&id);
    continue;
   }
   if at<=now{
    deadlines.pop_first();
    scheduled_deadline.remove(&id);
    active.insert(id);
   }else{
    break;
   }
  }
  let mut dead=Vec::new();
  let stepped=std::mem::take(&mut active);
  for id in &stepped{
   if let Some(conn)=clients.get_mut(id){
    if !conn.step(&poll,Token(*id as usize)){
     dead.push(*id);
    }
   }
  }
  for id in dead{
   virtual_ready_set.remove(&id);
   cancel_deadline_entry(id,&mut deadlines,&mut scheduled_deadline);
   if let Some(conn)=clients.remove(&id){
    conn.teardown(&poll);
   }
  }
  let now=Instant::now();
  for id in stepped{
   if let Some(conn)=clients.get(&id){
    refresh_schedule(id,conn,now,&mut virtual_ready_set,&mut deadlines,&mut scheduled_deadline);
   }
  }
  let timeout=if !virtual_ready_set.is_empty(){
   Some(Duration::ZERO)
  }else{
   let mut next_timeout:Option<Duration>=None;
   while let Some(&(at,id))=deadlines.first(){
    if !clients.contains_key(&id){
     deadlines.pop_first();
     scheduled_deadline.remove(&id);
     continue;
    }
    next_timeout=Some(at.saturating_duration_since(now));
    break;
   }
   next_timeout
  };
  match poll.poll(&mut events,timeout){
   Ok(())=>{},
   Err(error) if error.kind()==io::ErrorKind::Interrupted=>continue,
   Err(_)=>break,
  }
  for event in events.iter(){
   if event.token()==WAKE{continue;}
   let id=event.token().0 as u64;
   let Some(conn)=clients.get_mut(&id) else{continue;};
   if !conn.connected&&(event.is_writable()||event.is_readable()||event.is_error()){
    match conn.socket.take_error(){
     Ok(Some(error))|Err(error)=>{
      if let Some(tx)=conn.ready_tx.take(){let _=tx.send(Err(error));}
      conn.fatal=true;
      active.insert(id);
      continue;
     }
     Ok(None)=>{},
    }
    match conn.socket.peer_addr(){
     Ok(_)=>{
      conn.connected=true;
      if let Some(tx)=conn.ready_tx.take(){let _=tx.send(Ok(()));}
      conn.read_ready=event.is_readable();
      conn.write_blocked=false;
      conn.write_ready = !conn.pending.is_empty();
      active.insert(id);
     }
     Err(error) if matches!(error.kind(),io::ErrorKind::NotConnected|io::ErrorKind::WouldBlock)=>{},
     Err(error)=>{
      if let Some(tx)=conn.ready_tx.take(){let _=tx.send(Err(error));}
      conn.fatal=true;
      active.insert(id);
     }
    }
   }else if conn.connected{
    if event.is_readable()||event.is_read_closed(){conn.read_ready=true;}
    if event.is_writable(){
     conn.write_blocked=false;
     conn.write_ready = !conn.pending.is_empty();
    }
    if event.is_error()||(event.is_write_closed()&&!conn.read_ready){conn.fatal=true;}
    active.insert(id);
   }
  }
 }
 for (_,conn) in clients.drain(){
  conn.teardown(&poll);
 }
}
#[cfg(test)]
mod tests{
 use super::*;
 use crate::wire_service::{ActorWireServer,InboundLimits};
 use crate::wire_replies::ReplyStatus;
 use crate::wire_routed::RoutedWire;
 use cel_runtime::{Runtime,ActorDecision};
 use cel_schema::Value;
 use std::collections::BTreeMap;
 #[test]
 fn pipelined_calls_correlate_over_one_nonblocking_tcp_connection(){
  let runtime=Runtime::new(3,8).unwrap();
  let actor=runtime.spawn(16,|request:RoutedWire,_|{
   let value=Value::Record(BTreeMap::from([
    (1,Value::U64(request.envelope.request_id as u64))
   ]));
   request.reply(ReplyStatus::Ok,value).unwrap();
   ActorDecision::Continue
  }).unwrap();
  let mut server=ActorWireServer::bind_routed(
   &runtime,"127.0.0.1:0",actor,InboundLimits::default()
  ).unwrap();
  let mut client=WireClient::connect(server.local_addr(),ClientLimits::default()).unwrap();
  let handle=client.handle();
  let req=WireEnvelope{
   actor_type_id:101,schema_version:1,handler_id:7,request_id:0,
   arguments:Value::Record(BTreeMap::new())
  };
  let a=handle.call(req.clone(),Duration::from_secs(2)).unwrap();
  let b=handle.call(req,Duration::from_secs(2)).unwrap();
  let a_id=a.request_id;
  let b_id=b.request_id;
  assert_ne!(a_id,b_id);
  let got_a=a.wait(Duration::from_secs(3)).unwrap();
  let got_b=b.wait(Duration::from_secs(3)).unwrap();
  assert_eq!(got_a.request_id,a_id);
  assert_eq!(got_b.request_id,b_id);
  assert_eq!(client.pending_calls(),0);
  client.shutdown();
  server.shutdown();
 }
 #[test]
 fn terminal_client_shutdown_releases_pending_receipts_and_write_budget(){
  let runtime=Runtime::new(2,8).unwrap();
  let actor=runtime.spawn(8,|_request:RoutedWire,_|ActorDecision::Continue).unwrap();
  let mut server=ActorWireServer::bind_routed(
   &runtime,"127.0.0.1:0",actor,InboundLimits::default()
  ).unwrap();
  let mut client=WireClient::connect(server.local_addr(),ClientLimits::default()).unwrap();
  let original=WireEnvelope{
   actor_type_id:101,schema_version:1,handler_id:7,request_id:0,
   arguments:Value::Record(BTreeMap::new())
  };
  let pending=client.handle().call(original,Duration::from_secs(20)).unwrap();
  client.shutdown();
  assert_eq!(pending.wait(Duration::from_secs(1)),Err(CallError::Closed));
  assert_eq!(client.pending_calls(),0);
  assert_eq!(client.handle().pending_write_bytes(),0);
  server.shutdown();
 }
 #[test]
 fn fire_and_forget_notify_uses_no_pending_call_slot(){
  let runtime=Runtime::new(2,8).unwrap();
  let (tx,rx)=mpsc::sync_channel(2);
  let actor=runtime.spawn(8,move|wire:RoutedWire,_|{
   tx.send(wire.envelope.request_id).unwrap();
   ActorDecision::Continue
  }).unwrap();
  let mut server=ActorWireServer::bind_routed(
   &runtime,"127.0.0.1:0",actor,InboundLimits::default()
  ).unwrap();
  let mut client=WireClient::connect(server.local_addr(),ClientLimits::default())
   .unwrap();
  let msg=WireEnvelope{
   actor_type_id:101,schema_version:1,handler_id:7,request_id:777,
   arguments:Value::Record(BTreeMap::new())
  };
  client.handle().notify(msg).unwrap();
  assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(),0);
  assert_eq!(client.pending_calls(),0);
  client.shutdown();
  server.shutdown();
 }
 #[test]
 fn hundreds_of_one_way_messages_do_not_starve_same_socket_rpc_reply(){
  use std::sync::atomic::{AtomicUsize,Ordering};
  let runtime=Runtime::new(4,8).unwrap();
  let received=Arc::new(AtomicUsize::new(0));
  let count=Arc::clone(&received);
  let actor=runtime.spawn(1024,move|request:RoutedWire,_|{
   if request.envelope.request_id==0{
    count.fetch_add(1,Ordering::Relaxed);
   }else{
    request.reply(ReplyStatus::Ok,Value::U64(777)).unwrap();
   }
   ActorDecision::Continue
  }).unwrap();
  let mut server=ActorWireServer::bind_routed(
   &runtime,"127.0.0.1:0",actor,
   InboundLimits{max_pending_frames:512,..InboundLimits::default()}
  ).unwrap();
  let mut client=WireClient::connect(server.local_addr(),ClientLimits{
   command_capacity:512,..ClientLimits::default()
  }).unwrap();
  let request=WireEnvelope{
   actor_type_id:101,schema_version:1,handler_id:7,request_id:0,
   arguments:Value::Record(BTreeMap::new())
  };
  for _ in 0..300{
   client.handle().notify(request.clone()).unwrap();
  }
  let result=client.handle().call(request,Duration::from_secs(8))
   .unwrap().wait(Duration::from_secs(8)).unwrap();
  assert_eq!(result.body,Value::U64(777));
  assert_eq!(result.status,ReplyStatus::Ok);
  assert_eq!(received.load(Ordering::Relaxed),300);
  client.shutdown();server.shutdown();
 }
 #[test]
 fn cancelled_unsent_behind_partial_write_is_reclaimed_independently(){
  let poll=Poll::new().unwrap();
  let waker=Arc::new(Waker::new(poll.registry(),WAKE).unwrap());
  let book=Arc::new(WireCallBook::with_namespace(4,17).unwrap());
  let now=Instant::now();
  let partly=book.register(10,1,now,Duration::from_secs(5)).unwrap();
  let unsent=book.register(10,1,now,Duration::from_secs(5)).unwrap();
  let (control_tx,_control_rx)=mpsc::channel();
  let shard=Arc::new(ReactorShard{
   waker,
   wake_pending:AtomicBool::new(false),
   control_tx:Mutex::new(control_tx),
   dirty_clients:Mutex::new(Vec::new()),
  });
  let shared=Shared{
   client_id:1,shard,dirty:AtomicBool::new(false),
   commands:Mutex::new(None),stopped:AtomicBool::new(false),
   outstanding_bytes:AtomicUsize::new(10),
   prune_epoch:AtomicU64::new(0),limit_bytes:100,
   book:Arc::clone(&book),
  };
  let mut pending=VecDeque::from([
   SendCommand{bytes:vec![1;6],offset:3,request_id:Some(partly.request_id)},
   SendCommand{bytes:vec![2;4],offset:0,request_id:Some(unsent.request_id)},
  ]);
  assert!(book.cancel(partly.request_id));
  assert!(book.cancel(unsent.request_id));
  assert_eq!(prune_unsent(&shared,&mut pending,now),1);
  assert_eq!(pending.len(),1);
  assert_eq!(pending[0].offset,3);
  assert_eq!(shared.outstanding_bytes.load(Ordering::Acquire),6);
  assert_eq!(partly.wait(Duration::from_millis(10)),Err(CallError::Cancelled));
  assert_eq!(unsent.wait(Duration::from_millis(10)),Err(CallError::Cancelled));
 }
 #[test]
 fn cancelling_a_pending_rpc_resolves_receipt_without_stopping_socket(){
  let runtime=Runtime::new(2,8).unwrap();
  let actor=runtime.spawn(8,|_request:RoutedWire,_|ActorDecision::Continue).unwrap();
  let mut server=ActorWireServer::bind_routed(
   &runtime,"127.0.0.1:0",actor,InboundLimits::default()
  ).unwrap();
  let mut client=WireClient::connect(server.local_addr(),ClientLimits::default())
   .unwrap();
  let request=WireEnvelope{
   actor_type_id:44,schema_version:1,handler_id:7,request_id:0,
   arguments:Value::Record(BTreeMap::new())
  };
  let receipt=client.handle().call(request,Duration::from_secs(20)).unwrap();
  let id=receipt.request_id;
  assert!(client.handle().cancel(id));
  assert_eq!(receipt.wait(Duration::from_secs(1)),Err(CallError::Cancelled));
  assert!(!client.handle().cancel(id));
  assert_eq!(client.pending_calls(),0);
  assert!(!client.handle().is_stopped());
  client.shutdown();server.shutdown();
 }
 #[test]
 fn completing_one_reply_and_starting_next_resets_only_new_frame_clock(){
  use crate::wire_replies::{encode as encode_reply,WireReply,ReplyStatus};
  let frame=encode_reply(&WireReply{
   actor_type_id:7,schema_version:1,request_id:5,
   status:ReplyStatus::Ok,body:Value::Null
  }).unwrap();
  let mut decoder=ReplyDecoder::new();
  let mut started=None;
  let t0=Instant::now();
  assert!(decoder.feed(&frame[..5]).unwrap().is_empty());
  update_partial_reply_clock(&decoder,0,&mut started,t0);
  assert_eq!(started,Some(t0));
  let mut rest=frame[5..].to_vec();
  rest.extend_from_slice(&frame[..4]); // next frame's prefix
  let decoded=decoder.feed(&rest).unwrap();
  assert_eq!(decoded.len(),1);
  let t1=t0+Duration::from_secs(3);
  update_partial_reply_clock(&decoder,decoded.len(),&mut started,t1);
  assert_eq!(started,Some(t1));
  // A trickle that does not complete the second frame must not reset t1.
  assert!(decoder.feed(&frame[4..8]).unwrap().is_empty());
  update_partial_reply_clock(&decoder,0,&mut started,t1+Duration::from_secs(1));
  assert_eq!(started,Some(t1));
  assert_eq!(decoder.feed(&frame[8..]).unwrap().len(),1);
  update_partial_reply_clock(&decoder,1,&mut started,t1+Duration::from_secs(2));
  assert_eq!(started,None);
 }
 #[test]
 fn incomplete_reply_expires_even_when_no_call_is_pending(){
  let listener=std::net::TcpListener::bind("127.0.0.1:0").unwrap();
  let addr=listener.local_addr().unwrap();
  let (tx,rx)=mpsc::sync_channel(1);
  let peer=thread::spawn(move||{
   let (mut socket,_)=listener.accept().unwrap();
   socket.write_all(&128u32.to_le_bytes()).unwrap();
   tx.send(()).unwrap();
   socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
   let mut byte=[0u8;1];
   let _=socket.read(&mut byte);
  });
  let mut client=WireClient::connect(addr,ClientLimits{
   partial_reply_timeout:Duration::from_millis(50),
   ..ClientLimits::default()
  }).unwrap();
  rx.recv_timeout(Duration::from_secs(2)).unwrap();
  let until=Instant::now()+Duration::from_secs(2);
  while !client.handle().is_stopped()&&Instant::now()<until{
   thread::sleep(Duration::from_millis(10));
  }
  assert!(client.handle().is_stopped(),"stalled reply must close client");
  assert_eq!(client.pending_calls(),0);
  assert_eq!(client.handle().pending_write_bytes(),0);
  client.shutdown();
  peer.join().unwrap();
 }
 #[test]
 fn write_stall_clock_tracks_progress_and_never_written_queue(){
  let start=Instant::now();
  let mut stalled=None;
  update_write_stall_clock(true,false,&mut stalled,start);
  assert_eq!(stalled,Some(start));
  let later=start+Duration::from_secs(4);
  update_write_stall_clock(true,false,&mut stalled,later);
  assert_eq!(stalled,Some(start),"new admissions do not reset stall age");
  assert_eq!(partial_deadline_delay(stalled,later,Duration::from_secs(5)),
   Some(Duration::from_secs(1)));
  assert_eq!(partial_deadline_delay(stalled,start+Duration::from_secs(6),
   Duration::from_secs(5)),Some(Duration::ZERO));
  update_write_stall_clock(true,true,&mut stalled,later);
  assert_eq!(stalled,Some(later),"successful write refreshes stall clock");
  update_write_stall_clock(false,false,&mut stalled,later);
  assert_eq!(stalled,None);
 }
 #[test]
 fn rejects_zero_write_stall_deadline(){
  let error=WireClient::connect("127.0.0.1:9",ClientLimits{
   write_stall_timeout:Duration::ZERO,
   ..ClientLimits::default()
  }).err().expect("must reject zero deadline before TCP connect");
  assert_eq!(error.kind(),io::ErrorKind::InvalidInput);
 }
 #[test]
 fn partial_write_clock_is_absolute_and_resets_between_frames(){
  let start=Instant::now();
  let mut partial=None;
  update_partial_write_clock(true,&mut partial,start);
  assert_eq!(partial,Some(start));
  let trickle=start+Duration::from_secs(3);
  update_partial_write_clock(true,&mut partial,trickle);
  assert_eq!(partial,Some(start),"trickle must not refresh deadline");
  assert_eq!(partial_deadline_delay(partial,trickle,Duration::from_secs(10)),
   Some(Duration::from_secs(7)));
  assert_eq!(partial_deadline_delay(partial,start+Duration::from_secs(11),
   Duration::from_secs(10)),Some(Duration::ZERO));
  update_partial_write_clock(false,&mut partial,trickle);
  assert_eq!(partial,None);
  let next=trickle+Duration::from_secs(1);
  update_partial_write_clock(true,&mut partial,next);
  assert_eq!(partial,Some(next),"next frame needs fresh deadline");
 }
 #[test]
 fn rejects_zero_partial_write_deadline(){
  let error=WireClient::connect("127.0.0.1:9",ClientLimits{
   partial_write_timeout:Duration::ZERO,
   ..ClientLimits::default()
  }).err().expect("must reject zero deadline before network access");
  assert_eq!(error.kind(),io::ErrorKind::InvalidInput);
 }
 #[test]
 fn rejects_zero_partial_reply_deadline(){
  let error=WireClient::connect("127.0.0.1:9",ClientLimits{
   partial_reply_timeout:Duration::ZERO,
   ..ClientLimits::default()
  }).err().expect("must reject zero deadline before network access");
  assert_eq!(error.kind(),io::ErrorKind::InvalidInput);
 }
 #[test]
 fn remote_plaintext_requires_explicit_unsafe_opt_in(){
  let result=WireClient::connect(
   "192.0.2.1:1",ClientLimits::default()
  );
  assert!(matches!(result,Err(ref e) if e.kind()==io::ErrorKind::PermissionDenied));
 }
 #[test]
 fn deadline_heap_compacts_stale_entries_under_mixed_deadlines(){
  use std::collections::BTreeSet;
  let mut deadlines=BTreeSet::<(Instant,u64)>::new();
  let mut sched=HashMap::<u64,Instant>::new();
  let t0=Instant::now();
  // Connection 1 holds a short valid deadline at the head of the ordered set.
  schedule_deadline_entry(1,t0+Duration::from_secs(1),&mut deadlines,&mut sched);
  // Connection 2 repeatedly refreshes a longer deadline behind connection 1.
  for i in 0..10_000u64{
   schedule_deadline_entry(2,t0+Duration::from_secs(30)+Duration::from_micros(i),&mut deadlines,&mut sched);
  }
  assert_eq!(sched.len(),2);
  assert_eq!(deadlines.len(),2,"incremental deadline set must retain zero stale entries");
  assert_eq!(deadlines.first().copied(),Some((t0+Duration::from_secs(1),1)));
  cancel_deadline_entry(1,&mut deadlines,&mut sched);
  assert_eq!(deadlines.len(),1);
  assert_eq!(deadlines.first().copied(),Some((t0+Duration::from_secs(30)+Duration::from_micros(9_999),2)));
 }
}
