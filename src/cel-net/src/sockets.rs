//! VM-scoped persistent sockets, owned by one nonblocking poll thread.
//! Handles are never reused; a cancelled/partial stream operation closes its
//! stream, so a caller cannot unknowingly repeat consumed bytes or writes.
use std::{collections::{BTreeSet,HashMap,HashSet,VecDeque},io::{self,Read,Write},net::SocketAddr,sync::{Arc,Mutex,MutexGuard,OnceLock,atomic::{AtomicBool,AtomicI32,AtomicU32,AtomicU8,AtomicU64,Ordering}},time::{Duration,Instant}};
use arc_swap::ArcSwapOption;
use cel_timer::wheel::{HierarchicalWheel,TimerHandle};
use mio::{Poll,Events,Interest,Token,Waker,net::{TcpListener,TcpStream}};
use cel_tls::{ServerConfig,TlsStream};
use crate::exchange::{self,Exchanges,WakeHandle};
fn lock_direct<T>(m:&Mutex<T>)->MutexGuard<'_,T>{m.lock().unwrap_or_else(|e|e.into_inner())}
const WAKE:Token=Token(0);
const TURN_BYTES:usize=64*1024;
const DIRECT_WRITE_TURN_BYTES:usize=1024*1024;
const TURN_CALLS:usize=32;
/// A TLS connection that cannot finish its handshake in this window is closed.
/// Without a bound, half-open handshakes would hold slots forever.
const HANDSHAKE_TIMEOUT:Duration=Duration::from_secs(10);
/// A pending Connect is re-checked on this cadence instead of waiting for a
/// writability edge: on Windows that edge can be delivered before the socket is
/// registered, which would leave the connect waiting forever.
const CONNECT_RETRY:Duration=Duration::from_millis(2);
/// Maximum payload or read limit for a persistent socket operation, in bytes.
pub const MAX_BYTES:usize=u32::MAX as usize;
/// Bound the number of Packet4 messages in a single socket operation.
pub const MAX_FRAMES:usize=128;
/// Default bound for queued concurrent writes waiting behind an active socket write.
pub const DEFAULT_MAX_QUEUED_WRITES:usize=1024;
static NEXT_HANDLE:AtomicU64=AtomicU64::new(1);
fn invalid(message:&str)->io::Error{io::Error::new(io::ErrorKind::InvalidInput,message)}
fn closed()->io::Error{io::Error::new(io::ErrorKind::Interrupted,"socket closed or operation cancelled")}
/// One persistent socket operation. Handles must belong to the receiving reactor.
#[derive(Debug)]
pub enum Request {
    /// Bind a TCP listener. Port zero requests an OS-assigned port.
    Listen(SocketAddr),
    /// Bind a TLS listener using the provided PEM certificate chain and private key.
    TlsListen(SocketAddr, String, String),
    /// Connect and complete TLS using the server name and an optional PEM CA.
    TlsConnect(SocketAddr, String, Option<String>),
    /// Connect to a numeric TCP endpoint.
    Connect(SocketAddr),
    /// Accept a connection on a listener handle.
    Accept(u64),
    /// Read up to the given byte count. A clean EOF returns empty bytes.
    Read(u64, usize),
    /// Read exactly the given byte count. A premature EOF is an error.
    ReadExact(u64, usize),
    /// Read one big-endian four-byte length frame, limited to the given payload size.
    ReadFrame(u64, usize),
    /// Read up to a bounded number of ready Packet4 messages, with no batching delay.
    ReadFrames(u64, usize, usize),
    /// Read one big-endian two-byte length frame, limited to the given payload size.
    ReadFrame2(u64, usize),
    /// Read a line up to the byte limit, stripping the terminating LF.
    ReadLine(u64, usize),
    /// Read up to the byte limit, including the specified 1–8 byte delimiter.
    ReadUntil(u64, usize, Vec<u8>),
    /// Write all supplied bytes.
    Write(u64, Vec<u8>),
    /// Write multiple byte chunks via OS vectored I/O (`writev` / `WSASend`) without flattening.
    WriteVectored(u64, Vec<Vec<u8>>),
    /// Write a payload preceded by its big-endian four-byte length.
    WriteFrame(u64, Vec<u8>),
    /// Scatter/gather a bounded batch of Packet4 messages, in order.
    WriteFrames(u64, Vec<Arc<Vec<u8>>>),
    /// Resume a partially completed direct Packet4 write bound to its original request.
    WritePartial(u64, PartialWrite),
    /// Write up to 65535 payload bytes preceded by their big-endian two-byte length.
    WriteFrame2(u64, Vec<u8>),
    /// Write a payload without LF and append one LF.
    WriteLine(u64, Vec<u8>),
    /// Close a listener or connection and complete its pending work with errors.
    Close(u64),
    /// Query the local address of a listener or connection.
    LocalAddr(u64),
    /// Query the remote address of a connection.
    PeerAddr(u64),
    /// Query TCP_NODELAY on a connected TCP or TLS transport.
    NoDelay(u64),
    /// Change TCP_NODELAY on a connected TCP or TLS transport.
    SetNoDelay(u64, bool),
}

/// Successful result for a submitted socket operation.
#[derive(Debug)]
pub enum Value {
    /// New listener or connection handle, scoped to the reactor.
    Handle(u64),
    /// Raw or exact read result.
    Bytes(Vec<u8>),
    /// Complete frame, line, or delimiter read. `None` denotes clean EOF.
    Frame(Option<Vec<u8>>),
    /// A nonempty batch of complete messages, or clean EOF.
    Frames(Option<Vec<Vec<u8>>>),
    /// Payload bytes written, excluding any length prefix or appended LF.
    Count(u64),
    /// Whether the close request found an existing handle.
    Closed(bool),
    /// Current TCP_NODELAY value, or true after a successful update.
    OptionValue(bool),
    /// Local or remote numeric endpoint, including port.
    Address(String),
}

/// Completion to correlate with the ID supplied when submitting an operation.
pub struct Completion {
    /// Caller-supplied operation ID.
    pub id: u64,
    /// Socket result or the I/O error that ended the operation.
    pub result: io::Result<Value>,
}
/// An accepted TCP stream (and optional TLS server config) not yet registered on a reactor.
pub struct AcceptedStream {
    stream: TcpStream,
    tls: Option<Arc<ServerConfig>>,
}
enum Mode{Raw,Exact,Frame{header:[u8;4],width:usize,used:usize,length:Option<usize>},Frames(usize),Line,Until(Vec<u8>)}
enum Work{Connect,Accept,Read{limit:usize,mode:Mode,bytes:Vec<u8>},Write{bytes:Vec<u8>,offset:usize,reported:usize},WriteVectored{chunks:Vec<Vec<u8>>,chunk_idx:usize,offset:usize,reported:usize},WriteFrames{frames:Vec<Arc<Vec<u8>>>,headers:Vec<[u8;4]>,part_idx:usize,offset:usize,reported:usize}}
struct Pending{id:u64,deadline:Option<Instant>,work:Work}
enum Progress{Complete(Value),Blocked,More}
#[derive(Default)]
struct StreamBuf{data:Option<Arc<Vec<u8>>>,pos:usize,end:usize}
impl StreamBuf{
 #[inline] fn len(&self)->usize{self.end-self.pos}
 #[inline] fn is_empty(&self)->bool{self.pos==self.end}
 #[inline] fn as_slice(&self)->&[u8]{self.data.as_deref().map_or(&[],|d|&d[self.pos..self.end])}
 #[inline] fn shrink_if_empty(&mut self){
  if self.pos==self.end{
   self.pos=0;
   self.end=0;
   self.data=None;
  }
 }
 #[inline] fn consume(&mut self,n:usize){
  self.pos+=n;
  if self.pos==self.end{self.pos=0;self.end=0;}
  else if self.pos>=32768&&self.pos*2>=self.end{
   if let Some(arc)=self.data.as_mut(){
    if Arc::strong_count(arc)==1{
     let rem=self.end-self.pos;
     Arc::make_mut(arc).copy_within(self.pos..self.end,0);
     self.pos=0;self.end=rem;
    }
   }
  }
 }
 #[inline] fn pop_front(&mut self)->Option<u8>{
  if self.is_empty(){return None;}
  let b=self.data.as_ref()?[self.pos];self.consume(1);Some(b)
 }
 fn push_front_slice(&mut self,prefix:&[u8]){
  if prefix.is_empty(){return;}
  if self.pos>=prefix.len()&&self.data.as_ref().is_some_and(|a|Arc::strong_count(a)==1){
   self.pos-=prefix.len();
   Arc::make_mut(self.data.as_mut().unwrap())[self.pos..self.pos+prefix.len()].copy_from_slice(prefix);
  }else{
   let rem=self.len();
   let cur_len=self.data.as_ref().map_or(0,|d|d.len());
   let mut next=Vec::with_capacity((prefix.len()+rem).max(cur_len));
   next.extend_from_slice(prefix);
   next.extend_from_slice(self.as_slice());
   self.end=next.len();
   if next.len()<cur_len{next.resize(cur_len,0);}
   self.data=Some(Arc::new(next));self.pos=0;
  }
 }
 fn read_from<R:Read>(&mut self,stream:&mut R,chunk:usize)->io::Result<usize>{
  let need_alloc=match self.data.as_ref(){
   None=>true,
   Some(arc)=>Arc::strong_count(arc)>1,
  };
  if need_alloc{
   let rem=self.end-self.pos;
   let target=(rem+chunk.min(65536)).max(chunk.clamp(4096,65536));
   let mut next=vec![0u8;target];
   if rem>0{
    if let Some(prev)=self.data.as_ref(){
     next[..rem].copy_from_slice(&prev[self.pos..self.end]);
    }
   }
   self.data=Some(Arc::new(next));
   self.pos=0;
   self.end=rem;
  }
  let data=Arc::make_mut(self.data.as_mut().unwrap());
  if self.pos==self.end{self.pos=0;self.end=0;}
  else if self.pos>0&&data.len()-self.end<4096{
   let rem=self.end-self.pos;
   data.copy_within(self.pos..self.end,0);
   self.pos=0;self.end=rem;
  }
  let want=chunk.clamp(4096,65536);
  if data.len()<want{data.resize(want,0);}
  if data.len()-self.end<4096{
   let needed=self.end+chunk.min(65536);
   data.resize(needed,0);
  }
  let avail=(data.len()-self.end).min(chunk);
  let n=stream.read(&mut data[self.end..self.end+avail])?;
  self.end+=n;
  Ok(n)
 }
}
/// One readiness event returned by `DirectPoller` (full-duplex `EPOLLIN` + `EPOLLOUT`).
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct DirectPollEvent{
 pub handle:u64,
 pub readable:bool,
 pub writable:bool,
}
/// Non-blocking worker-thread epoll poller for direct TCP read & write readiness.
/// Allows idle scheduler workers to harvest ready `DirectTcp` sockets inline
/// via `epoll_wait(timeout=0)` and schedule woken actors onto their own local
/// deque without waking a dedicated reactor thread or bouncing through futexes.
#[cfg(target_os="linux")]
#[repr(align(64))]
struct DirectPollerShard{
 epfd:std::os::fd::RawFd,
 wake_fd:std::os::fd::RawFd,
 armed_readers:std::sync::atomic::AtomicUsize,
 polling:AtomicBool,
 parked_in_poll:AtomicBool,
 parked_worker:std::sync::atomic::AtomicUsize,
 wake_signaled:AtomicBool,
 has_deadlines:AtomicBool,
 next_deadline_ns:AtomicU64,
 /// Dedicated per-shard I/O timing wheel (strictly isolated from the business
 /// `WaitRegistry` timing wheel; reuses `cel_timer::wheel::HierarchicalWheel`).
 deadlines:Mutex<HierarchicalWheel<u64>>,
}
#[cfg(target_os="linux")]
impl DirectPollerShard{
 fn new()->io::Result<Self>{
  let epfd=unsafe{libc::epoll_create1(libc::EPOLL_CLOEXEC)};
  if epfd<0{return Err(io::Error::last_os_error());}
  let wake_fd=unsafe{libc::eventfd(0,libc::EFD_NONBLOCK|libc::EFD_CLOEXEC)};
  if wake_fd<0{
   let err=io::Error::last_os_error();
   let _=unsafe{libc::close(epfd)};
   return Err(err);
  }
  let mut ev=libc::epoll_event{events:libc::EPOLLIN as u32,u64:0};
  if unsafe{libc::epoll_ctl(epfd,libc::EPOLL_CTL_ADD,wake_fd,&mut ev)}<0{
   let err=io::Error::last_os_error();
   let _=unsafe{libc::close(wake_fd)};
   let _=unsafe{libc::close(epfd)};
   return Err(err);
  }
  Ok(Self{
   epfd,
   wake_fd,
   armed_readers:std::sync::atomic::AtomicUsize::new(0),
   polling:AtomicBool::new(false),
   parked_in_poll:AtomicBool::new(false),
   parked_worker:std::sync::atomic::AtomicUsize::new(usize::MAX),
   wake_signaled:AtomicBool::new(false),
   has_deadlines:AtomicBool::new(false),
   next_deadline_ns:AtomicU64::new(0),
   deadlines:Mutex::new(HierarchicalWheel::new()),
  })
 }
 #[inline]
 fn clamp_timeout_ms(&self,timeout_ms:i32)->i32{
  if timeout_ms==0{return 0;}
  let next_ns=self.next_deadline_ns.load(Ordering::Acquire);
  if next_ns==0{return timeout_ms;}
  let now_ns=instant_to_rel_ns(Instant::now());
  let dl_ms=if next_ns<=now_ns{0}else{
   let rem_ns=next_ns-now_ns;
   let ms=rem_ns.div_ceil(1_000_000);
   ms.min(i32::MAX as u64) as i32
  };
  if timeout_ms<0{dl_ms}else{timeout_ms.min(dl_ms)}
 }
 #[inline]
 fn sync_next_deadline(&self,wheel:&HierarchicalWheel<u64>){
  match wheel.next_due(){
   Some(at)=>{
    self.next_deadline_ns.store(instant_to_rel_ns(at),Ordering::Release);
    self.has_deadlines.store(true,Ordering::Release);
   }
   None=>{
    self.next_deadline_ns.store(0,Ordering::Release);
    self.has_deadlines.store(false,Ordering::Release);
   }
  }
 }
 fn wake(&self){
  if self.parked_in_poll.load(Ordering::SeqCst)&&!self.wake_signaled.swap(true,Ordering::AcqRel){
   let val:u64=1;
   let _=unsafe{libc::write(self.wake_fd,&val as *const u64 as *const libc::c_void,8)};
  }
 }
 #[inline]
 fn drain_wake(&self){
  self.wake_signaled.store(false,Ordering::Release);
  let mut buf:u64=0;
  let _=unsafe{libc::read(self.wake_fd,&mut buf as *mut u64 as *mut libc::c_void,8)};
 }
 #[inline]
 fn decode_event(ev:libc::epoll_event)->DirectPollEvent{
  const READ_MASK:u32=(libc::EPOLLIN|libc::EPOLLRDHUP|libc::EPOLLERR|libc::EPOLLHUP) as u32;
  const WRITE_MASK:u32=(libc::EPOLLOUT|libc::EPOLLERR|libc::EPOLLHUP) as u32;
  DirectPollEvent{
   handle:ev.u64,
   readable:(ev.events&READ_MASK)!=0,
   writable:(ev.events&WRITE_MASK)!=0,
  }
 }
 fn poll_nonblocking_events_uninit(&self,out:&mut [std::mem::MaybeUninit<DirectPollEvent>])->usize{
  if out.is_empty()||self.armed_readers.load(Ordering::Acquire)==0{return 0;}
  if self.polling.compare_exchange(false,true,Ordering::Acquire,Ordering::Relaxed).is_err(){return 0;}
  let mut events=[std::mem::MaybeUninit::<libc::epoll_event>::uninit();256];
  let cap=out.len().min(events.len()) as libc::c_int;
  let n=unsafe{libc::epoll_wait(self.epfd,events.as_mut_ptr() as *mut libc::epoll_event,cap,0)};
  let mut wrote=0usize;
  let mut saw_wake=false;
  if n>0{
   for ev in &events[..n as usize]{
    let ev=unsafe{ev.assume_init()};
    if ev.u64==0{saw_wake=true;}else{out[wrote].write(Self::decode_event(ev));wrote+=1;}
   }
  }
  if saw_wake{self.drain_wake();}
  self.polling.store(false,Ordering::Release);
  wrote
 }
 fn poll_blocking_events_uninit(&self,worker_index:usize,out:&mut [std::mem::MaybeUninit<DirectPollEvent>],timeout_ms:i32,should_park:&dyn Fn()->bool)->Option<usize>{
  if out.is_empty()||self.armed_readers.load(Ordering::Acquire)==0{return None;}
  if self.polling.compare_exchange(false,true,Ordering::Acquire,Ordering::Relaxed).is_err(){return None;}
  self.parked_worker.store(worker_index,Ordering::Release);
  self.parked_in_poll.store(true,Ordering::SeqCst);
  if self.armed_readers.load(Ordering::SeqCst)==0||!should_park(){
   self.parked_in_poll.store(false,Ordering::Release);
   self.polling.store(false,Ordering::Release);
   return None;
  }
  let wait_ms=self.clamp_timeout_ms(timeout_ms);
  let mut events=[std::mem::MaybeUninit::<libc::epoll_event>::uninit();256];
  let cap=out.len().min(events.len()) as libc::c_int;
  let n=unsafe{libc::epoll_wait(self.epfd,events.as_mut_ptr() as *mut libc::epoll_event,cap,wait_ms)};
  self.parked_in_poll.store(false,Ordering::Release);
  let mut wrote=0usize;
  let mut saw_wake=false;
  if n>0{
   for ev in &events[..n as usize]{
    let ev=unsafe{ev.assume_init()};
    if ev.u64==0{saw_wake=true;}else{out[wrote].write(Self::decode_event(ev));wrote+=1;}
   }
  }
  if saw_wake||self.wake_signaled.load(Ordering::Acquire){self.drain_wake();}
  self.polling.store(false,Ordering::Release);
  Some(wrote)
 }
}
#[cfg(target_os="linux")]
impl Drop for DirectPollerShard{
 fn drop(&mut self){
  let _=unsafe{libc::close(self.wake_fd)};
  let _=unsafe{libc::close(self.epfd)};
 }
}
#[cfg(target_os="linux")]
pub struct DirectPoller{
 shards:Box<[DirectPollerShard]>,
 shard_mask:usize,
}
/// Number of low bits reserved in 64-bit socket handles for `DirectPoller` / `Reactor` shard routing (`4,096` shards max).
pub const HANDLE_SHARD_BITS:u32=12;
pub const MAX_DIRECT_POLLER_SHARDS:usize=1<<HANDLE_SHARD_BITS;
pub const HANDLE_SHARD_MASK:usize=MAX_DIRECT_POLLER_SHARDS-1;

#[inline(always)]
pub const fn handle_shard_index(handle:u64)->usize{
 (handle as usize)&HANDLE_SHARD_MASK
}

/// Single-instruction 32-bit shift extracting the 20-bit per-shard wait-free slot (`bits 12..32`).
#[inline(always)]
pub const fn handle_local_slot(handle:u64)->usize{
 ((handle as u32)>>HANDLE_SHARD_BITS) as usize
}

#[cfg(target_os="linux")]
impl DirectPoller{
 pub fn new()->io::Result<Self>{Self::with_shards(1)}
 pub fn with_shards(shards:usize)->io::Result<Self>{
  let count=shards.max(1).next_power_of_two().clamp(1,MAX_DIRECT_POLLER_SHARDS);
  let mut list=Vec::with_capacity(count);
  for _ in 0..count{list.push(DirectPollerShard::new()?);}
  Ok(Self{shards:list.into_boxed_slice(),shard_mask:count-1})
 }
 #[inline]
 pub fn shard_count(&self)->usize{self.shards.len()}
 #[inline]
 fn shard_for(&self,handle:u64)->&DirectPollerShard{
  &self.shards[(handle as usize)&self.shard_mask]
 }
 pub(crate) fn register_fd(&self,fd:std::os::fd::RawFd,handle:u64,write_interest:bool){
  let mut events=(libc::EPOLLIN|libc::EPOLLRDHUP|libc::EPOLLET) as u32;
  if write_interest{events|=libc::EPOLLOUT as u32;}
  let mut ev=libc::epoll_event{events,u64:handle};
  let _=unsafe{libc::epoll_ctl(self.shard_for(handle).epfd,libc::EPOLL_CTL_ADD,fd,&mut ev)};
 }
 pub(crate) fn deregister_fd(&self,fd:std::os::fd::RawFd,handle:u64){
  let _=unsafe{libc::epoll_ctl(self.shard_for(handle).epfd,libc::EPOLL_CTL_DEL,fd,std::ptr::null_mut())};
 }
 pub(crate) fn register(&self,stream:&mut TcpStream,handle:u64){
  use std::os::fd::AsRawFd;
  self.register_fd(stream.as_raw_fd(),handle,false);
 }
 pub(crate) fn register_with_write(&self,stream:&mut TcpStream,handle:u64){
  use std::os::fd::AsRawFd;
  self.register_fd(stream.as_raw_fd(),handle,true);
 }
 pub(crate) fn register_listener(&self,listener:&mut TcpListener,handle:u64){
  use std::os::fd::AsRawFd;
  self.register_fd(listener.as_raw_fd(),handle,false);
 }
 pub(crate) fn deregister_listener(&self,listener:&mut TcpListener,handle:u64){
  use std::os::fd::AsRawFd;
  self.deregister_fd(listener.as_raw_fd(),handle);
 }
 pub(crate) fn set_write_interest(&self,fd:std::os::fd::RawFd,handle:u64,enabled:bool){
  let mut events=(libc::EPOLLIN|libc::EPOLLRDHUP|libc::EPOLLET) as u32;
  if enabled{events|=libc::EPOLLOUT as u32;}
  let mut ev=libc::epoll_event{events,u64:handle};
  let _=unsafe{libc::epoll_ctl(self.shard_for(handle).epfd,libc::EPOLL_CTL_MOD,fd,&mut ev)};
 }
 pub(crate) fn deregister(&self,stream:&mut TcpStream,handle:u64){
  use std::os::fd::AsRawFd;
  self.deregister_fd(stream.as_raw_fd(),handle);
 }
 #[inline]
 pub(crate) fn inc_armed(&self,handle:u64){self.shard_for(handle).armed_readers.fetch_add(1,Ordering::Release);}
 #[inline]
 pub(crate) fn dec_armed(&self,handle:u64){self.shard_for(handle).armed_readers.fetch_sub(1,Ordering::Relaxed);}
 /// Insert an I/O deadline into this socket's dedicated per-shard timing wheel in O(1).
 pub(crate) fn schedule_deadline(&self,handle:u64,deadline:Instant)->u64{
  let shard=self.shard_for(handle);
  let mut guard=lock_direct(&shard.deadlines);
  let prev_ns=shard.next_deadline_ns.load(Ordering::Acquire);
  let timer=guard.insert(deadline,handle);
  shard.sync_next_deadline(&guard);
  let new_ns=shard.next_deadline_ns.load(Ordering::Acquire);
  drop(guard);
  if new_ns!=0&&(prev_ns==0||new_ns<prev_ns){
   shard.wake();
  }
  timer.raw()
 }
 /// Cancel a previously scheduled I/O deadline in O(1) using its `TimerHandle`.
 pub(crate) fn cancel_deadline(&self,handle:u64,timer_raw:u64){
  let Some(timer)=TimerHandle::from_raw(timer_raw) else{return;};
  let shard=self.shard_for(handle);
  let mut guard=lock_direct(&shard.deadlines);
  let _=guard.remove(timer);
  shard.sync_next_deadline(&guard);
 }
 pub fn drain_expired_deadlines(&self,shard_idx:usize,now:Instant,out:&mut Vec<u64>){
  let shard=&self.shards[shard_idx&self.shard_mask];
  if !shard.has_deadlines.load(Ordering::Acquire){return;}
  let mut guard=lock_direct(&shard.deadlines);
  guard.expire_due(now,usize::MAX,out);
  shard.sync_next_deadline(&guard);
 }
 pub fn wake(&self){
  for shard in self.shards.iter(){shard.wake();}
 }
 pub fn wake_worker(&self,worker_index:usize){
  let home=worker_index&self.shard_mask;
  let s=&self.shards[home];
  if s.parked_in_poll.load(Ordering::SeqCst)&&s.parked_worker.load(Ordering::Acquire)==worker_index{
   s.wake();
   return;
  }
  for offset in 1..self.shards.len(){
   let shard=&self.shards[(home+offset)&self.shard_mask];
   if shard.parked_in_poll.load(Ordering::SeqCst)&&shard.parked_worker.load(Ordering::Acquire)==worker_index{
    shard.wake();
    return;
   }
  }
 }
 /// Non-blocking poll of `worker_index`'s home shard only (O(1), preserves worker affinity).
 pub fn poll_home_nonblocking_events_uninit(&self,worker_index:usize,out:&mut [std::mem::MaybeUninit<DirectPollEvent>])->usize{
  if out.is_empty(){return 0;}
  self.shards[worker_index&self.shard_mask].poll_nonblocking_events_uninit(out)
 }
 /// Non-blocking poll biased to `worker_index`'s home shard, then helping peers.
 pub fn poll_nonblocking_events_uninit(&self,worker_index:usize,out:&mut [std::mem::MaybeUninit<DirectPollEvent>])->usize{
  if out.is_empty(){return 0;}
  let home=worker_index&self.shard_mask;
  let n=self.shards[home].poll_nonblocking_events_uninit(out);
  if n>0||self.shards.len()==1{return n;}
  for offset in 1..self.shards.len(){
   let idx=(home+offset)&self.shard_mask;
   let n=self.shards[idx].poll_nonblocking_events_uninit(out);
   if n>0{return n;}
  }
  0
 }
 /// Blocking poll biased to `worker_index`'s home shard, falling back to any peer shard with armed waiters.
 pub fn poll_blocking_events_uninit(&self,worker_index:usize,out:&mut [std::mem::MaybeUninit<DirectPollEvent>],timeout_ms:i32,should_park:&dyn Fn()->bool)->Option<usize>{
  if out.is_empty(){return None;}
  let home=worker_index&self.shard_mask;
  if let Some(n)=self.shards[home].poll_blocking_events_uninit(worker_index,out,timeout_ms,should_park){return Some(n);}
  for offset in 1..self.shards.len(){
   let idx=(home+offset)&self.shard_mask;
   if let Some(n)=self.shards[idx].poll_blocking_events_uninit(worker_index,out,timeout_ms,should_park){return Some(n);}
  }
  None
 }
 /// Blocking poll of `worker_index`'s home shard plus any orphan shards (`idx >= active_workers`),
 /// never stealing another active worker's home epfd.
 pub fn poll_home_or_orphan_blocking_events_uninit(&self,worker_index:usize,active_workers:usize,out:&mut [std::mem::MaybeUninit<DirectPollEvent>],timeout_ms:i32,should_park:&dyn Fn()->bool)->Option<usize>{
  if out.is_empty(){return None;}
  let home=worker_index&self.shard_mask;
  if let Some(n)=self.shards[home].poll_blocking_events_uninit(worker_index,out,timeout_ms,should_park){return Some(n);}
  if self.shards.len()>active_workers{
   for idx in active_workers..self.shards.len(){
    if let Some(n)=self.shards[idx].poll_blocking_events_uninit(worker_index,out,timeout_ms,should_park){return Some(n);}
   }
  }
  None
 }
 pub fn poll_nonblocking(&self,worker_index:usize,out:&mut [u64])->usize{
  let mut evs=[std::mem::MaybeUninit::<DirectPollEvent>::uninit();256];
  let cap=out.len().min(evs.len());
  let n=self.poll_nonblocking_events_uninit(worker_index,&mut evs[..cap]);
  for i in 0..n{out[i]=unsafe{evs[i].assume_init().handle};}
  n
 }
 pub fn poll_blocking(&self,worker_index:usize,out:&mut [u64],timeout_ms:i32,should_park:&dyn Fn()->bool)->Option<usize>{
  let mut evs=[std::mem::MaybeUninit::<DirectPollEvent>::uninit();256];
  let cap=out.len().min(evs.len());
  let n=self.poll_blocking_events_uninit(worker_index,&mut evs[..cap],timeout_ms,should_park)?;
  for i in 0..n{out[i]=unsafe{evs[i].assume_init().handle};}
  Some(n)
 }
}
#[cfg(not(target_os="linux"))]
#[repr(align(64))]
struct DirectPollerShard{
 poll:Mutex<(Poll,Events)>,
 registry:mio::Registry,
 waker:mio::Waker,
 armed_readers:std::sync::atomic::AtomicUsize,
 polling:AtomicBool,
 parked_in_poll:AtomicBool,
 parked_worker:std::sync::atomic::AtomicUsize,
 wake_signaled:AtomicBool,
 has_deadlines:AtomicBool,
 next_deadline_ns:AtomicU64,
 /// Dedicated per-shard I/O timing wheel (strictly isolated from the business
 /// `WaitRegistry` timing wheel; reuses `cel_timer::wheel::HierarchicalWheel`).
 deadlines:Mutex<HierarchicalWheel<u64>>,
}
#[cfg(not(target_os="linux"))]
impl DirectPollerShard{
 fn new()->io::Result<Self>{
  let poll=Poll::new()?;
  let registry=poll.registry().try_clone()?;
  let waker=mio::Waker::new(poll.registry(),Token(0))?;
  Ok(Self{
   poll:Mutex::new((poll,Events::with_capacity(256))),
   registry,
   waker,
   armed_readers:std::sync::atomic::AtomicUsize::new(0),
   polling:AtomicBool::new(false),
   parked_in_poll:AtomicBool::new(false),
   parked_worker:std::sync::atomic::AtomicUsize::new(usize::MAX),
   wake_signaled:AtomicBool::new(false),
   has_deadlines:AtomicBool::new(false),
   next_deadline_ns:AtomicU64::new(0),
   deadlines:Mutex::new(HierarchicalWheel::new()),
  })
 }
 #[inline]
 fn clamp_timeout_ms(&self,timeout_ms:i32)->i32{
  if timeout_ms==0{return 0;}
  let next_ns=self.next_deadline_ns.load(Ordering::Acquire);
  if next_ns==0{return timeout_ms;}
  let now_ns=instant_to_rel_ns(Instant::now());
  let dl_ms=if next_ns<=now_ns{0}else{
   let rem_ns=next_ns-now_ns;
   let ms=rem_ns.div_ceil(1_000_000);
   ms.min(i32::MAX as u64) as i32
  };
  if timeout_ms<0{dl_ms}else{timeout_ms.min(dl_ms)}
 }
 #[inline]
 fn sync_next_deadline(&self,wheel:&HierarchicalWheel<u64>){
  match wheel.next_due(){
   Some(at)=>{
    self.next_deadline_ns.store(instant_to_rel_ns(at),Ordering::Release);
    self.has_deadlines.store(true,Ordering::Release);
   }
   None=>{
    self.next_deadline_ns.store(0,Ordering::Release);
    self.has_deadlines.store(false,Ordering::Release);
   }
  }
 }
 fn wake(&self){
  if self.parked_in_poll.load(Ordering::SeqCst)&&!self.wake_signaled.swap(true,Ordering::AcqRel){
   let _=self.waker.wake();
  }
 }
 #[inline]
 fn decode_event(ev:&mio::event::Event)->DirectPollEvent{
  let err=ev.is_error();
  DirectPollEvent{
   handle:ev.token().0 as u64,
   readable:ev.is_readable()||ev.is_read_closed()||err,
   writable:ev.is_writable()||ev.is_write_closed()||err,
  }
 }
 fn poll_nonblocking_events_uninit(&self,out:&mut [std::mem::MaybeUninit<DirectPollEvent>])->usize{
  if out.is_empty()||self.armed_readers.load(Ordering::Acquire)==0{return 0;}
  if self.polling.compare_exchange(false,true,Ordering::Acquire,Ordering::Relaxed).is_err(){return 0;}
  let mut wrote=0usize;
  let mut saw_wake=false;
  {
   let mut guard=lock_direct(&self.poll);
   let (poll,events)=&mut *guard;
   if poll.poll(events,Some(Duration::ZERO)).is_ok(){
    for ev in events.iter(){
     if ev.token()==Token(0){saw_wake=true;}
     else if wrote<out.len(){
      out[wrote].write(Self::decode_event(ev));
      wrote+=1;
     }
    }
   }
  }
  if saw_wake{self.wake_signaled.store(false,Ordering::Release);}
  self.polling.store(false,Ordering::Release);
  wrote
 }
 fn poll_blocking_events_uninit(&self,worker_index:usize,out:&mut [std::mem::MaybeUninit<DirectPollEvent>],timeout_ms:i32,should_park:&dyn Fn()->bool)->Option<usize>{
  if out.is_empty()||self.armed_readers.load(Ordering::Acquire)==0{return None;}
  if self.polling.compare_exchange(false,true,Ordering::Acquire,Ordering::Relaxed).is_err(){return None;}
  self.parked_worker.store(worker_index,Ordering::Release);
  self.parked_in_poll.store(true,Ordering::SeqCst);
  if self.armed_readers.load(Ordering::SeqCst)==0||!should_park(){
   self.parked_in_poll.store(false,Ordering::Release);
   self.polling.store(false,Ordering::Release);
   return None;
  }
  let wait_ms=self.clamp_timeout_ms(timeout_ms);
  let timeout=if wait_ms<0{None}else{Some(Duration::from_millis(wait_ms as u64))};
  let mut wrote=0usize;
  let mut saw_wake=false;
  {
   let mut guard=lock_direct(&self.poll);
   let (poll,events)=&mut *guard;
   if poll.poll(events,timeout).is_ok(){
    for ev in events.iter(){
     if ev.token()==Token(0){saw_wake=true;}
     else if wrote<out.len(){
      out[wrote].write(Self::decode_event(ev));
      wrote+=1;
     }
    }
   }
  }
  self.parked_in_poll.store(false,Ordering::Release);
  if saw_wake||self.wake_signaled.load(Ordering::Acquire){
   self.wake_signaled.store(false,Ordering::Release);
  }
  self.polling.store(false,Ordering::Release);
  Some(wrote)
 }
}
#[cfg(not(target_os="linux"))]
pub struct DirectPoller{
 shards:Box<[DirectPollerShard]>,
 shard_mask:usize,
}
#[cfg(not(target_os="linux"))]
impl DirectPoller{
 pub fn new()->io::Result<Self>{Self::with_shards(1)}
 pub fn with_shards(shards:usize)->io::Result<Self>{
  let count=shards.max(1).next_power_of_two().clamp(1,MAX_DIRECT_POLLER_SHARDS);
  let mut list=Vec::with_capacity(count);
  for _ in 0..count{list.push(DirectPollerShard::new()?);}
  Ok(Self{shards:list.into_boxed_slice(),shard_mask:count-1})
 }
 #[inline]
 pub fn shard_count(&self)->usize{self.shards.len()}
 #[inline]
 fn shard_for(&self,handle:u64)->&DirectPollerShard{
  &self.shards[(handle as usize)&self.shard_mask]
 }
 pub(crate) fn register(&self,stream:&mut TcpStream,handle:u64){
  let _=self.shard_for(handle).registry.register(stream,Token(handle as usize),Interest::READABLE);
 }
 pub(crate) fn register_with_write(&self,stream:&mut TcpStream,handle:u64){
  let _=self.shard_for(handle).registry.register(stream,Token(handle as usize),Interest::READABLE.add(Interest::WRITABLE));
 }
 pub(crate) fn set_write_interest(&self,stream:&mut TcpStream,handle:u64,enabled:bool){
  let interest=if enabled{Interest::READABLE.add(Interest::WRITABLE)}else{Interest::READABLE};
  let _=self.shard_for(handle).registry.reregister(stream,Token(handle as usize),interest);
 }
 pub(crate) fn deregister(&self,stream:&mut TcpStream,handle:u64){
  let _=self.shard_for(handle).registry.deregister(stream);
 }
 pub(crate) fn register_listener(&self,listener:&mut TcpListener,handle:u64){
  let _=self.shard_for(handle).registry.register(listener,Token(handle as usize),Interest::READABLE);
 }
 pub(crate) fn deregister_listener(&self,listener:&mut TcpListener,handle:u64){
  let _=self.shard_for(handle).registry.deregister(listener);
 }
 pub(crate) fn register_udp(&self,socket:&mut mio::net::UdpSocket,handle:u64){
  let _=self.shard_for(handle).registry.register(socket,Token(handle as usize),Interest::READABLE);
 }
 pub(crate) fn deregister_udp(&self,socket:&mut mio::net::UdpSocket,handle:u64){
  let _=self.shard_for(handle).registry.deregister(socket);
 }
 #[inline]
 pub(crate) fn inc_armed(&self,handle:u64){self.shard_for(handle).armed_readers.fetch_add(1,Ordering::Release);}
 #[inline]
 pub(crate) fn dec_armed(&self,handle:u64){self.shard_for(handle).armed_readers.fetch_sub(1,Ordering::Relaxed);}
 /// Insert an I/O deadline into this socket's dedicated per-shard timing wheel in O(1).
 pub(crate) fn schedule_deadline(&self,handle:u64,deadline:Instant)->u64{
  let shard=self.shard_for(handle);
  let mut guard=lock_direct(&shard.deadlines);
  let prev_ns=shard.next_deadline_ns.load(Ordering::Acquire);
  let timer=guard.insert(deadline,handle);
  shard.sync_next_deadline(&guard);
  let new_ns=shard.next_deadline_ns.load(Ordering::Acquire);
  drop(guard);
  if new_ns!=0&&(prev_ns==0||new_ns<prev_ns){
   shard.wake();
  }
  timer.raw()
 }
 /// Cancel a previously scheduled I/O deadline in O(1) using its `TimerHandle`.
 pub(crate) fn cancel_deadline(&self,handle:u64,timer_raw:u64){
  let Some(timer)=TimerHandle::from_raw(timer_raw) else{return;};
  let shard=self.shard_for(handle);
  let mut guard=lock_direct(&shard.deadlines);
  let _=guard.remove(timer);
  shard.sync_next_deadline(&guard);
 }
 pub fn drain_expired_deadlines(&self,shard_idx:usize,now:Instant,out:&mut Vec<u64>){
  let shard=&self.shards[shard_idx&self.shard_mask];
  if !shard.has_deadlines.load(Ordering::Acquire){return;}
  let mut guard=lock_direct(&shard.deadlines);
  guard.expire_due(now,usize::MAX,out);
  shard.sync_next_deadline(&guard);
 }
 pub fn wake(&self){
  for shard in self.shards.iter(){shard.wake();}
 }
 pub fn wake_worker(&self,worker_index:usize){
  let home=worker_index&self.shard_mask;
  let s=&self.shards[home];
  if s.parked_in_poll.load(Ordering::SeqCst)&&s.parked_worker.load(Ordering::Acquire)==worker_index{
   s.wake();
   return;
  }
  for offset in 1..self.shards.len(){
   let shard=&self.shards[(home+offset)&self.shard_mask];
   if shard.parked_in_poll.load(Ordering::SeqCst)&&shard.parked_worker.load(Ordering::Acquire)==worker_index{
    shard.wake();
    return;
   }
  }
 }
 /// Non-blocking poll of `worker_index`'s home shard only (O(1), preserves worker affinity).
 pub fn poll_home_nonblocking_events_uninit(&self,worker_index:usize,out:&mut [std::mem::MaybeUninit<DirectPollEvent>])->usize{
  if out.is_empty(){return 0;}
  self.shards[worker_index&self.shard_mask].poll_nonblocking_events_uninit(out)
 }
 /// Non-blocking poll biased to `worker_index`'s home shard, then helping peers.
 pub fn poll_nonblocking_events_uninit(&self,worker_index:usize,out:&mut [std::mem::MaybeUninit<DirectPollEvent>])->usize{
  if out.is_empty(){return 0;}
  let home=worker_index&self.shard_mask;
  let n=self.shards[home].poll_nonblocking_events_uninit(out);
  if n>0||self.shards.len()==1{return n;}
  for offset in 1..self.shards.len(){
   let idx=(home+offset)&self.shard_mask;
   let n=self.shards[idx].poll_nonblocking_events_uninit(out);
   if n>0{return n;}
  }
  0
 }
 /// Blocking poll biased to `worker_index`'s home shard, falling back to any peer shard with armed waiters.
 pub fn poll_blocking_events_uninit(&self,worker_index:usize,out:&mut [std::mem::MaybeUninit<DirectPollEvent>],timeout_ms:i32,should_park:&dyn Fn()->bool)->Option<usize>{
  if out.is_empty(){return None;}
  let home=worker_index&self.shard_mask;
  if let Some(n)=self.shards[home].poll_blocking_events_uninit(worker_index,out,timeout_ms,should_park){return Some(n);}
  for offset in 1..self.shards.len(){
   let idx=(home+offset)&self.shard_mask;
   if let Some(n)=self.shards[idx].poll_blocking_events_uninit(worker_index,out,timeout_ms,should_park){return Some(n);}
  }
  None
 }
 /// Blocking poll of `worker_index`'s home shard plus any orphan shards (`idx >= active_workers`),
 /// never stealing another active worker's home epfd.
 pub fn poll_home_or_orphan_blocking_events_uninit(&self,worker_index:usize,active_workers:usize,out:&mut [std::mem::MaybeUninit<DirectPollEvent>],timeout_ms:i32,should_park:&dyn Fn()->bool)->Option<usize>{
  if out.is_empty(){return None;}
  let home=worker_index&self.shard_mask;
  if let Some(n)=self.shards[home].poll_blocking_events_uninit(worker_index,out,timeout_ms,should_park){return Some(n);}
  if self.shards.len()>active_workers{
   for idx in active_workers..self.shards.len(){
    if let Some(n)=self.shards[idx].poll_blocking_events_uninit(worker_index,out,timeout_ms,should_park){return Some(n);}
   }
  }
  None
 }
 pub fn poll_nonblocking(&self,worker_index:usize,out:&mut [u64])->usize{
  let mut evs=[std::mem::MaybeUninit::<DirectPollEvent>::uninit();256];
  let cap=out.len().min(evs.len());
  let n=self.poll_nonblocking_events_uninit(worker_index,&mut evs[..cap]);
  for i in 0..n{out[i]=unsafe{evs[i].assume_init().handle};}
  n
 }
 pub fn poll_blocking(&self,worker_index:usize,out:&mut [u64],timeout_ms:i32,should_park:&dyn Fn()->bool)->Option<usize>{
  let mut evs=[std::mem::MaybeUninit::<DirectPollEvent>::uninit();256];
  let cap=out.len().min(evs.len());
  let n=self.poll_blocking_events_uninit(worker_index,&mut evs[..cap],timeout_ms,should_park)?;
  for i in 0..n{out[i]=unsafe{evs[i].assume_init().handle};}
  Some(n)
 }
}
struct DirectClosedQueue{
 has_closed:AtomicBool,
 handles:Mutex<Vec<u64>>,
}
impl DirectClosedQueue{
 fn new()->Arc<Self>{Arc::new(Self{has_closed:AtomicBool::new(false),handles:Mutex::new(Vec::new())})}
 fn push(&self,handle:u64){
  if handle==0{return;}
  lock_direct(&self.handles).push(handle);
  self.has_closed.store(true,Ordering::Release);
 }
 fn drain(&self)->Vec<u64>{
  if !self.has_closed.load(Ordering::Acquire)||!self.has_closed.swap(false,Ordering::AcqRel){return Vec::new();}
  std::mem::take(&mut *lock_direct(&self.handles))
 }
}
thread_local! {
 static DIRECT_READ_SCRATCH:std::cell::RefCell<Box<[u8]>>=std::cell::RefCell::new(vec![0u8;65536].into_boxed_slice());
}
#[inline]
fn read_direct_empty_with<R>(stream:&mut impl Read,read_cap:usize,f:impl FnOnce(&[u8])->R)->io::Result<R>{
 let cap=read_cap.min(8192);
 DIRECT_READ_SCRATCH.with(|cell|{
  let mut scratch=cell.borrow_mut();
  let n=stream.read(&mut scratch[..cap])?;
  Ok(f(&scratch[..n]))
 })
}
#[inline]
fn read_direct_empty(stream:&mut impl Read,read_cap:usize)->io::Result<Vec<u8>>{
 read_direct_empty_with(stream,read_cap,|bytes|bytes.to_vec())
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct DirectReadTicket{
 pub invocation:u64,
 pub ordinal:u64,
}
pub trait DirectReadHook:Send+Sync{
 fn on_direct_read(&self,ticket:DirectReadTicket,timed_out:bool,readable:bool);
 fn on_direct_write(&self,_ticket:DirectReadTicket,_timed_out:bool,_writable:bool){}
}
const READ_IDLE:u8=0;
const READ_READY:u8=1;
const READ_ARMED:u8=2;

const FLAG_REACTOR_READ_BUSY:u8=1<<0;
const FLAG_REACTOR_WRITE_BUSY:u8=1<<1;
const FLAG_PARTIAL_WRITE_PENDING:u8=1<<2;
const FLAG_WRITE_POISONED:u8=1<<3;
const FLAG_BUFFER_NON_EMPTY:u8=1<<4;
const FLAG_IS_TLS:u8=1<<5;

const IO_CLOSED_BIT:u64=1u64<<63;

fn io_time_epoch()->Instant{
 static EPOCH:OnceLock<Instant>=OnceLock::new();
 *EPOCH.get_or_init(Instant::now)
}
#[inline]
fn instant_to_rel_ns(at:Instant)->u64{
 let epoch=io_time_epoch();
 at.saturating_duration_since(epoch).as_nanos().min(u64::MAX as u128).max(1) as u64
}
#[inline]
fn rel_ns_to_instant(rel_ns:u64)->Instant{
 io_time_epoch()+Duration::from_nanos(rel_ns)
}

struct WheelDeadlineSlot{
 deadline_ns:AtomicU64,
 guard:Mutex<(u64,u64)>,
}
impl WheelDeadlineSlot{
 #[inline]
 fn new()->Self{
  Self{deadline_ns:AtomicU64::new(0),guard:Mutex::new((0,0))}
 }
 #[inline]
 fn cancel(&self,poller:&DirectPoller,handle:u64){
  let old_raw={
   let mut g=lock_direct(&self.guard);
   let old=g.1;
   *g=(0,0);
   self.deadline_ns.store(0,Ordering::Release);
   old
  };
  if old_raw!=0{poller.cancel_deadline(handle,old_raw);}
 }
 #[inline]
 fn ensure(&self,poller:&DirectPoller,handle:u64,dl:Instant,dl_ns:u64,closed:&AtomicBool){
  let cur_ns=self.deadline_ns.load(Ordering::Acquire);
  if cur_ns!=0&&dl_ns>=cur_ns{return;}
  let mut g=lock_direct(&self.guard);
  if g.0!=0&&dl_ns>=g.0{return;}
  if closed.load(Ordering::Acquire){return;}
  let new_raw=poller.schedule_deadline(handle,dl);
  let old_raw=g.1;
  *g=(dl_ns,new_raw);
  self.deadline_ns.store(dl_ns,Ordering::Release);
  drop(g);
  if old_raw!=0{poller.cancel_deadline(handle,old_raw);}
  if closed.load(Ordering::Acquire){
   self.cancel(poller,handle);
  }
 }
 #[inline]
 fn on_expired(&self,now_ns:u64){
  let mut g=lock_direct(&self.guard);
  if g.0!=0&&g.0<=now_ns{
   *g=(0,0);
   self.deadline_ns.store(0,Ordering::Release);
  }
 }
}
struct DirectHookBinding{
 actor_id:u64,
 hook:Arc<dyn DirectReadHook>,
}
enum DirectStream{
 Plain(TcpStream),
 Tls(Box<TlsStream<TcpStream>>),
}
impl DirectStream{
 #[inline]
 fn is_tls(&self)->bool{matches!(self,Self::Tls(_))}
 #[inline]
 fn alpn_protocol(&self)->Option<String>{
  match self{
   Self::Plain(_)=>None,
   Self::Tls(t)=>t.alpn_protocol().map(|b|String::from_utf8_lossy(b).into_owned()),
  }
 }
 #[inline]
 fn is_handshaking(&self)->bool{match self{Self::Plain(_)=>false,Self::Tls(t)=>t.is_handshaking()}}
 #[inline]
 fn wants_read(&self)->bool{match self{Self::Plain(_)=>false,Self::Tls(t)=>t.wants_read()}}
 #[inline]
 fn wants_write(&self)->bool{match self{Self::Plain(_)=>false,Self::Tls(t)=>t.wants_write()}}
 #[inline]
 fn write_nonblocking(&mut self,buf:&[u8])->io::Result<usize>{match self{Self::Plain(s)=>s.write(buf),Self::Tls(t)=>t.write_nonblocking(buf)}}
 #[inline]
 fn flush_nonblocking(&mut self)->io::Result<()>{match self{Self::Plain(s)=>s.flush(),Self::Tls(t)=>t.flush_nonblocking()}}
 #[inline]
 fn read_nonblocking(&mut self,buf:&mut [u8])->io::Result<usize>{match self{Self::Plain(s)=>s.read(buf),Self::Tls(t)=>t.read_nonblocking(buf)}}
 #[inline]
 fn tcp(&mut self)->&mut TcpStream{match self{Self::Plain(s)=>s,Self::Tls(t)=>t.tcp()}}
 #[inline]
 fn transport(&self)->&TcpStream{match self{Self::Plain(s)=>s,Self::Tls(t)=>t.transport()}}
 #[inline]
 fn set_nodelay(&self,enabled:bool)->io::Result<()>{self.transport().set_nodelay(enabled)}
 #[inline]
 fn nodelay(&self)->io::Result<bool>{self.transport().nodelay()}
 #[inline]
 fn local_addr(&self)->io::Result<SocketAddr>{self.transport().local_addr()}
 #[inline]
 fn peer_addr(&self)->io::Result<SocketAddr>{self.transport().peer_addr()}
 #[inline]
 fn shutdown(&self,how:std::net::Shutdown)->io::Result<()>{self.transport().shutdown(how)}
}
impl Read for DirectStream{
 #[inline]
 fn read(&mut self,buf:&mut [u8])->io::Result<usize>{match self{Self::Plain(s)=>s.read(buf),Self::Tls(t)=>t.read(buf)}}
}
impl Write for DirectStream{
 #[inline]
 fn write(&mut self,buf:&[u8])->io::Result<usize>{match self{Self::Plain(s)=>s.write(buf),Self::Tls(t)=>t.write(buf)}}
 #[inline]
 fn write_vectored(&mut self,bufs:&[io::IoSlice<'_>])->io::Result<usize>{match self{Self::Plain(s)=>s.write_vectored(bufs),Self::Tls(t)=>t.write_vectored(bufs)}}
 #[inline]
 fn flush(&mut self)->io::Result<()>{match self{Self::Plain(s)=>s.flush(),Self::Tls(t)=>t.flush()}}
}
#[cfg(unix)]
impl std::os::fd::AsRawFd for DirectStream{
 #[inline]
 fn as_raw_fd(&self)->std::os::fd::RawFd{self.transport().as_raw_fd()}
}
#[cfg(windows)]
impl std::os::windows::io::AsRawSocket for DirectStream{
 #[inline]
 fn as_raw_socket(&self)->std::os::windows::io::RawSocket{self.transport().as_raw_socket()}
}
fn connect_progress_stream(stream:&mut DirectStream)->io::Result<Progress>{
 match stream{
  DirectStream::Plain(tcp)=>connect_progress(tcp),
  DirectStream::Tls(session)=>match connect_progress(session.tcp()){
   Ok(Progress::Complete(_))=>loop{
    match session.flush(){
     Ok(())=>return Ok(if session.is_handshaking(){Progress::Blocked}else{Progress::Complete(Value::Count(0))}),
     Err(error) if error.kind()==io::ErrorKind::Interrupted=>continue,
     Err(error) if matches!(error.kind(),io::ErrorKind::WouldBlock|io::ErrorKind::NotConnected)=>return Ok(Progress::Blocked),
     Err(error)=>return Err(error),
    }
   },
   other=>other,
  },
 }
}
struct DirectTcpState{
 stream:Option<DirectStream>,
 slot_guard:Option<SocketSlot>,
 buffer:StreamBuf,
 write_buf:Vec<u8>,
 reactor_read_busy:bool,
 reactor_write_busy:bool,
 partial_write_pending:bool,
 write_poisoned:bool,
}
/// Remaining wire bytes from a partially completed direct Packet4 write.
/// Bound strictly to the originating request: if dropped before being handed
/// off to the Reactor, it poisons and closes the socket so no subsequent
/// request can ever observe a torn frame boundary or wrong byte count.
pub struct PartialWrite{
 direct:Arc<DirectTcp>,
 bytes:Vec<u8>,
 offset:usize,
 reported:usize,
 handed_off:bool,
}
impl std::fmt::Debug for PartialWrite{
 fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{
  f.debug_struct("PartialWrite").field("remaining",&self.bytes.len().saturating_sub(self.offset)).field("reported",&self.reported).field("handed_off",&self.handed_off).finish()
 }
}
impl PartialWrite{
 fn belongs_to(&self,direct:&Arc<DirectTcp>)->bool{Arc::ptr_eq(&self.direct,direct)}
 fn into_parts(mut self)->(Vec<u8>,usize,usize){
  self.handed_off=true;
  (std::mem::take(&mut self.bytes),self.offset,self.reported)
 }
 pub fn disarm_for_direct(&mut self,direct:&Arc<DirectTcp>,total_len:usize)->Option<usize>{
  if !Arc::ptr_eq(&self.direct,direct)||self.reported!=total_len{return None;}
  let remaining=self.bytes.len().saturating_sub(self.offset);
  if remaining>total_len{return None;}
  self.handed_off=true;
  Some(total_len-remaining)
 }
}
impl Drop for PartialWrite{
 fn drop(&mut self){
  if !self.handed_off{
   self.direct.poison_and_close_write();
  }
 }
}
/// Outcome of attempting a non-blocking direct raw TCP read or arming a direct
/// readiness callback on the owning `DirectTcp` handle.
pub enum DirectReadArmWith<R>{
 Immediate(R),
 Armed,
 Fallback,
}
pub enum DirectReadActiveOutcome<R>{
 Immediate(R),
 Armed,
 IoError(String),
 Fallback,
}
pub enum DirectReadArm{
 /// Read completed immediately with `bytes` (empty on EOF).
 Immediate(Vec<u8>),
 /// Socket would block; the readiness callback was atomically armed.
 Armed,
 /// Not eligible for direct arming (not owner, closed, busy, or error);
 /// caller should fall back to the normal Reactor channel path.
 Fallback,
}
#[derive(Clone,Debug)]
pub enum DirectReadMode{
 Exact,
 Line,
 Until(Vec<u8>),
}
pub enum DirectModeReadArm{
 /// Read completed: `Some(bytes)` for Exact/Line/Until, or `None` on clean EOF for Line/Until.
 Complete(Option<Vec<u8>>),
 /// Socket would block; `DirectPoller` `EPOLLIN` was atomically armed.
 Armed,
 /// Turn budget (`TURN_BYTES`) reached; caller should resume on next turn.
 More,
 /// Protocol or I/O error; socket has been fail-closed.
 Err(io::Error),
 /// Not eligible for direct arming (not owner, closed, busy, or poller absent);
 /// `bytes` was untouched so caller may fall back to Reactor.
 Fallback,
}
/// Outcome of a lock-free non-blocking direct TCP write or `EPOLLOUT` arm.
pub enum DirectWriteArm{
 /// All bytes (`bytes.len()`) were written to the socket.
 Complete(u64),
 /// Kernel send buffer filled (`EAGAIN`) after `written` total bytes; `EPOLLOUT` is armed.
 Armed{written:usize},
 /// Cooperative turn budget reached (`written < bytes.len()`) without `EAGAIN`; caller should yield and continue.
 More{written:usize},
 /// Not eligible or hard error; caller must fall back to Reactor (and hand off partial if `written > 0`).
 Fallback{written:usize},
}
/// Outcome of a non-blocking direct Packet4 write attempt.
pub enum DirectWrite{
 /// All frames were written to the socket; value is total payload bytes.
 Complete(u64),
 /// Zero bytes were written (busy, WouldBlock on first byte, not owner, or over limit).
 /// Caller may safely fall back to normal `Request::WriteFrames`.
 Retry,
 /// Some bytes (> 0) were already emitted on the wire before blocking/erroring.
 /// Caller MUST submit `Request::WritePartial` or drop `PartialWrite` (closing the socket).
 Partial(PartialWrite),
}
/// Non-blocking direct I/O handle owned by a single controlling Actor.
/// Uses a Go `pollDesc`-style 3-state atomic readiness machine (`IDLE/READY/ARMED`),
/// `ArcSwapOption` hook caching, and Go `fdMutex` reference counting (`io_refs`) so
/// Linux steady-state `recv`/`send`/arm/wake execute with ZERO socket mutex locks.
pub struct DirectTcp{
 handle:AtomicU64,
 owner_actor_id:AtomicU64,
 direct_enabled:AtomicBool,
 materialized:AtomicBool,
 closed:AtomicBool,
 /// Go `pollDesc` 3-state read machine: `READ_IDLE` (0), `READ_READY` (1), `READ_ARMED` (2).
 armed_state:AtomicU8,
 /// Go `pollDesc` 3-state write machine: `READ_IDLE` (0), `READ_READY` (1), `READ_ARMED` (2).
 write_armed_state:AtomicU8,
 /// Whether `EPOLLOUT` is currently registered on `DirectPoller` (armed on-demand on write `EAGAIN`).
 epollout_armed:AtomicBool,
 tls_read_wants_write:AtomicBool,
 tls_write_wants_read:AtomicBool,
 tls_flush_pending:AtomicBool,
 /// Mirror of `DirectTcpState` flags & `buffer.is_empty()` for lock-free fast-path checks.
 flags:AtomicU8,
 /// Go `fdMutex` refcount + `IO_CLOSED_BIT` preventing fd close while lock-free I/O runs.
 io_refs:AtomicU64,
 /// Cached raw fd for lock-free Linux `recv`/`send` (-1 on non-Linux or after close).
 raw_fd:AtomicI32,
 armed_invocation:AtomicU64,
 armed_ordinal:AtomicU64,
 armed_deadline_ns:AtomicU64,
 write_invocation:AtomicU64,
 write_ordinal:AtomicU64,
 write_deadline_ns:AtomicU64,
 wheel_deadline:WheelDeadlineSlot,
 hook_actor_id:AtomicU64,
 hook_binding:ArcSwapOption<DirectHookBinding>,
 closed_queue:Arc<DirectClosedQueue>,
 poller:Option<Arc<DirectPoller>>,
 inner:Mutex<DirectTcpState>,
}
impl Drop for DirectTcp{
 fn drop(&mut self){
  let handle=self.handle.load(Ordering::Acquire);
  self.close_io_refs();
  self.cancel_wheel_deadline(handle);
  if self.armed_state.swap(READ_IDLE,Ordering::AcqRel)==READ_ARMED{
   if let Some(poller)=&self.poller{poller.dec_armed(handle);}
  }
  if self.write_armed_state.swap(READ_IDLE,Ordering::AcqRel)==READ_ARMED{
   if let Some(poller)=&self.poller{poller.dec_armed(handle);}
  }
  if let Ok(mut state)=self.inner.lock(){
   if let Some(mut stream)=state.stream.take(){
    if let Some(poller)=&self.poller{poller.deregister(stream.tcp(),handle);}
    drop(stream);
   }
  }
 }
}
impl DirectTcp{
 fn new(stream:TcpStream,direct_enabled:bool,closed_queue:Arc<DirectClosedQueue>,poller:Option<Arc<DirectPoller>>)->Arc<Self>{
  Self::new_stream(DirectStream::Plain(stream),direct_enabled,closed_queue,poller)
 }
 fn new_stream(stream:DirectStream,direct_enabled:bool,closed_queue:Arc<DirectClosedQueue>,poller:Option<Arc<DirectPoller>>)->Arc<Self>{
  let init_flags=if stream.is_tls(){FLAG_IS_TLS}else{0};
  #[cfg(target_os="linux")]
  let raw_fd={
   use std::os::fd::AsRawFd;
   stream.as_raw_fd()
  };
  #[cfg(not(target_os="linux"))]
  let raw_fd:i32=-1;
  Arc::new(Self{
   handle:AtomicU64::new(0),
   owner_actor_id:AtomicU64::new(0),
   direct_enabled:AtomicBool::new(direct_enabled),
   materialized:AtomicBool::new(false),
   closed:AtomicBool::new(false),
   armed_state:AtomicU8::new(READ_IDLE),
   write_armed_state:AtomicU8::new(READ_IDLE),
   epollout_armed:AtomicBool::new(false),
   tls_read_wants_write:AtomicBool::new(false),
   tls_write_wants_read:AtomicBool::new(false),
   tls_flush_pending:AtomicBool::new(false),
   flags:AtomicU8::new(init_flags),
   io_refs:AtomicU64::new(0),
   raw_fd:AtomicI32::new(raw_fd),
   armed_invocation:AtomicU64::new(0),
   armed_ordinal:AtomicU64::new(0),
   armed_deadline_ns:AtomicU64::new(0),
   write_invocation:AtomicU64::new(0),
   write_ordinal:AtomicU64::new(0),
   write_deadline_ns:AtomicU64::new(0),
   wheel_deadline:WheelDeadlineSlot::new(),
   hook_actor_id:AtomicU64::new(0),
   hook_binding:ArcSwapOption::empty(),
   closed_queue,
   poller,
   inner:Mutex::new(DirectTcpState{
    stream:Some(stream),
    slot_guard:None,
    buffer:StreamBuf::default(),
    write_buf:Vec::new(),
    reactor_read_busy:false,
    reactor_write_busy:false,
    partial_write_pending:false,
    write_poisoned:false,
   }),
  })
 }
 #[inline]
 fn sync_flags(&self,state:&DirectTcpState){
  let mut bits=0u8;
  if state.reactor_read_busy{bits|=FLAG_REACTOR_READ_BUSY;}
  if state.reactor_write_busy{bits|=FLAG_REACTOR_WRITE_BUSY;}
  if state.partial_write_pending{bits|=FLAG_PARTIAL_WRITE_PENDING;}
  if state.write_poisoned{bits|=FLAG_WRITE_POISONED;}
  if !state.buffer.is_empty(){bits|=FLAG_BUFFER_NON_EMPTY;}
  if state.stream.as_ref().is_some_and(DirectStream::is_tls){bits|=FLAG_IS_TLS;}
  self.flags.store(bits,Ordering::Release);
 }
 #[inline]
 fn arm_epollout(&self,handle:u64){
  if !self.epollout_armed.load(Ordering::Relaxed)&&!self.epollout_armed.swap(true,Ordering::AcqRel){
   #[cfg(target_os="linux")]
   if let Some(fd)=self.acquire_io_ref(){
    if let Some(poller)=&self.poller{poller.set_write_interest(fd,handle,true);}
    self.release_io_ref();
   }
   #[cfg(not(target_os="linux"))]
   {
    let mut state=lock_direct(&self.inner);
    if let (Some(poller),Some(stream))=(&self.poller,state.stream.as_mut()){
     poller.set_write_interest(stream.tcp(),handle,true);
    }
   }
  }
 }
 #[inline]
 fn arm_epollout_locked(&self,state:&mut DirectTcpState,handle:u64){
  if !self.epollout_armed.load(Ordering::Relaxed)&&!self.epollout_armed.swap(true,Ordering::AcqRel){
   #[cfg(target_os="linux")]
   {
    let _=state;
    if let Some(fd)=self.acquire_io_ref(){
     if let Some(poller)=&self.poller{poller.set_write_interest(fd,handle,true);}
     self.release_io_ref();
    }
   }
   #[cfg(not(target_os="linux"))]
   if let (Some(poller),Some(stream))=(&self.poller,state.stream.as_mut()){
    poller.set_write_interest(stream.tcp(),handle,true);
   }
  }
 }
 #[inline]
 fn disarm_epollout(&self,handle:u64){
  if self.epollout_armed.load(Ordering::Relaxed)&&self.epollout_armed.swap(false,Ordering::AcqRel){
   #[cfg(target_os="linux")]
   if let Some(fd)=self.acquire_io_ref(){
    if let Some(poller)=&self.poller{poller.set_write_interest(fd,handle,false);}
    self.release_io_ref();
   }
   #[cfg(not(target_os="linux"))]
   {
    let mut state=lock_direct(&self.inner);
    if let (Some(poller),Some(stream))=(&self.poller,state.stream.as_mut()){
     poller.set_write_interest(stream.tcp(),handle,false);
    }
   }
  }
 }
 #[inline]
 fn disarm_epollout_locked(&self,state:&mut DirectTcpState,handle:u64){
  if self.epollout_armed.load(Ordering::Relaxed)&&self.epollout_armed.swap(false,Ordering::AcqRel){
   #[cfg(target_os="linux")]
   {
    let _=state;
    if let Some(fd)=self.acquire_io_ref(){
     if let Some(poller)=&self.poller{poller.set_write_interest(fd,handle,false);}
     self.release_io_ref();
    }
   }
   #[cfg(not(target_os="linux"))]
   if let (Some(poller),Some(stream))=(&self.poller,state.stream.as_mut()){
    poller.set_write_interest(stream.tcp(),handle,false);
   }
  }
 }
 #[cfg(target_os="linux")]
 #[inline]
 fn acquire_io_ref(&self)->Option<std::os::fd::RawFd>{
  let prev=self.io_refs.fetch_add(1,Ordering::Acquire);
  if (prev&IO_CLOSED_BIT)!=0{
   self.io_refs.fetch_sub(1,Ordering::Release);
   return None;
  }
  let fd=self.raw_fd.load(Ordering::Acquire);
  if fd<0{
   self.io_refs.fetch_sub(1,Ordering::Release);
   return None;
  }
  Some(fd)
 }
 #[cfg(target_os="linux")]
 #[inline]
 fn release_io_ref(&self){
  self.io_refs.fetch_sub(1,Ordering::Release);
 }
 fn close_io_refs(&self){
  self.io_refs.fetch_or(IO_CLOSED_BIT,Ordering::AcqRel);
  self.raw_fd.store(-1,Ordering::Release);
  let mut spins=0u32;
  while (self.io_refs.load(Ordering::Acquire)&!IO_CLOSED_BIT)!=0{
   if spins<64{std::hint::spin_loop();spins+=1;}else{std::thread::yield_now();}
  }
 }
 #[inline]
 fn cancel_wheel_deadline(&self,handle:u64){
  if let Some(poller)=&self.poller{self.wheel_deadline.cancel(poller,handle);}
 }
 #[inline]
 fn ensure_wheel_deadline(&self,handle:u64,dl:Instant,dl_ns:u64){
  let Some(poller)=&self.poller else{return;};
  self.wheel_deadline.ensure(poller,handle,dl,dl_ns,&self.closed);
 }
 #[inline]
 fn ensure_hook<F:FnOnce()->Arc<dyn DirectReadHook>>(&self,actor_id:u64,make_hook:F){
  if self.hook_actor_id.load(Ordering::Acquire)==actor_id{return;}
  self.hook_binding.store(Some(Arc::new(DirectHookBinding{actor_id,hook:make_hook()})));
  self.hook_actor_id.store(actor_id,Ordering::Release);
 }
 /// Clear any cached read/write wakeup hook so a mode switch (e.g. passive <-> active)
 /// installs its new hook instead of reusing a stale binding for the same `actor_id`.
 #[inline]
 pub fn clear_hook(&self){
  self.hook_actor_id.store(0,Ordering::Release);
  self.hook_binding.store(None);
 }
 #[inline]
 fn fire_armed_hook(&self,ticket:DirectReadTicket,timed_out:bool,readable:bool){
  let owner=self.owner_actor_id.load(Ordering::Acquire);
  let guard=self.hook_binding.load();
  if let Some(binding)=guard.as_deref(){
   if owner==0||binding.actor_id==owner||!readable{
    let hook=Arc::clone(&binding.hook);
    drop(guard);
    hook.on_direct_read(ticket,timed_out,readable);
   }
  }
 }
 #[inline]
 fn fire_armed_write_hook(&self,ticket:DirectReadTicket,timed_out:bool,writable:bool){
  let owner=self.owner_actor_id.load(Ordering::Acquire);
  let guard=self.hook_binding.load();
  if let Some(binding)=guard.as_deref(){
   if owner==0||binding.actor_id==owner||!writable{
    let hook=Arc::clone(&binding.hook);
    drop(guard);
    hook.on_direct_write(ticket,timed_out,writable);
   }
  }
 }
 #[inline]
 pub fn handle(&self)->u64{self.handle.load(Ordering::Acquire)}
 #[inline]
 pub fn owner_actor_id(&self)->u64{self.owner_actor_id.load(Ordering::Acquire)}
 #[inline]
 pub fn is_materialized(&self)->bool{self.materialized.load(Ordering::Acquire)}
 #[inline]
 pub fn try_mark_materialized(&self)->bool{
  self.materialized.compare_exchange(false,true,Ordering::AcqRel,Ordering::Acquire).is_ok()
 }
 #[inline]
 pub fn is_idle_for_transfer(&self)->bool{
  !self.closed.load(Ordering::Acquire)
   && !self.materialized.load(Ordering::Acquire)
   && self.armed_state.load(Ordering::Acquire)!=READ_ARMED
   && self.write_armed_state.load(Ordering::Acquire)!=READ_ARMED
   && (self.flags.load(Ordering::Acquire)&(FLAG_REACTOR_READ_BUSY|FLAG_REACTOR_WRITE_BUSY|FLAG_PARTIAL_WRITE_PENDING))==0
 }
 pub fn set_nodelay_direct(&self,enabled:bool)->io::Result<()>{
  #[cfg(target_os="linux")]
  {
   if let Some(fd)=self.acquire_io_ref(){
    let val:libc::c_int=if enabled{1}else{0};
    let rc=unsafe{libc::setsockopt(fd,libc::IPPROTO_TCP,libc::TCP_NODELAY,&val as *const libc::c_int as *const libc::c_void,std::mem::size_of::<libc::c_int>() as libc::socklen_t)};
    self.release_io_ref();
    return if rc==0{Ok(())}else{Err(io::Error::last_os_error())};
   }
   Err(closed())
  }
  #[cfg(not(target_os="linux"))]
  {
   let state=lock_direct(&self.inner);
   let Some(stream)=state.stream.as_ref() else{return Err(closed());};
   stream.set_nodelay(enabled)
  }
 }
 pub fn nodelay_direct(&self)->io::Result<bool>{
  #[cfg(target_os="linux")]
  {
   if let Some(fd)=self.acquire_io_ref(){
    let mut val:libc::c_int=0;
    let mut len:libc::socklen_t=std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    let rc=unsafe{libc::getsockopt(fd,libc::IPPROTO_TCP,libc::TCP_NODELAY,&mut val as *mut libc::c_int as *mut libc::c_void,&mut len)};
    self.release_io_ref();
    return if rc==0{Ok(val!=0)}else{Err(io::Error::last_os_error())};
   }
   Err(closed())
  }
  #[cfg(not(target_os="linux"))]
  {
   let state=lock_direct(&self.inner);
   let Some(stream)=state.stream.as_ref() else{return Err(closed());};
   stream.nodelay()
  }
 }
 pub fn local_addr_direct(&self)->io::Result<SocketAddr>{
  let state=lock_direct(&self.inner);
  let Some(stream)=state.stream.as_ref() else{return Err(closed());};
  stream.local_addr()
 }
 pub fn peer_addr_direct(&self)->io::Result<SocketAddr>{
  let state=lock_direct(&self.inner);
  let Some(stream)=state.stream.as_ref() else{return Err(closed());};
  stream.peer_addr()
 }
 pub fn alpn_protocol_direct(&self)->io::Result<String>{
  let state=lock_direct(&self.inner);
  let Some(stream)=state.stream.as_ref() else{return Err(closed());};
  Ok(stream.alpn_protocol().unwrap_or_default())
 }
 /// Zero-copy non-blocking `writev` fast path for plain TCP streams on Linux.
 /// Returns `Some(bytes_written)` (0 on immediate `EAGAIN`) or `None` if TLS/busy/closed/error.
 pub fn try_writev_plain(&self,actor_id:u64,slices:&[io::IoSlice<'_>])->Option<usize>{
  if actor_id==0||slices.is_empty(){return Some(0);}
  if self.owner_actor_id.load(Ordering::Acquire)!=actor_id
   ||!self.direct_enabled.load(Ordering::Acquire)
   ||self.closed.load(Ordering::Acquire){return None;}
  #[cfg(target_os="linux")]
  {
   const BLOCKED:u8=FLAG_REACTOR_WRITE_BUSY|FLAG_PARTIAL_WRITE_PENDING|FLAG_WRITE_POISONED|FLAG_IS_TLS;
   if (self.flags.load(Ordering::Acquire)&BLOCKED)!=0
    ||self.write_armed_state.load(Ordering::Acquire)==READ_ARMED{return None;}
   let fd=self.acquire_io_ref()?;
   if self.owner_actor_id.load(Ordering::Acquire)!=actor_id
    ||!self.direct_enabled.load(Ordering::Acquire)
    ||self.closed.load(Ordering::Acquire)
    ||(self.flags.load(Ordering::Acquire)&BLOCKED)!=0
    ||self.write_armed_state.load(Ordering::Acquire)==READ_ARMED
   {
    self.release_io_ref();
    return None;
   }
   let iov_cnt=slices.len().min(256) as libc::c_int;
   let res=loop{
    let hdr=libc::msghdr{
     msg_name:std::ptr::null_mut(),
     msg_namelen:0,
     msg_iov:slices.as_ptr() as *mut libc::iovec,
     msg_iovlen:iov_cnt as _,
     msg_control:std::ptr::null_mut(),
     msg_controllen:0,
     msg_flags:0,
    };
    let n=unsafe{libc::sendmsg(fd,&hdr,libc::MSG_DONTWAIT|libc::MSG_NOSIGNAL)};
    if n>=0{break Some(n as usize);}
    let err=io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO);
    if err==libc::EINTR{continue;}
    if err==libc::EAGAIN||err==libc::EWOULDBLOCK{break Some(0);}
    break None;
   };
   self.release_io_ref();
   res
  }
  #[cfg(not(target_os="linux"))]
  {
   let _=slices;
   None
  }
 }
 /// Anti-RST linger close (matching `eWSrv`'s `wsNet:lingerClose`):
 /// sends `FIN` (`Shutdown::Write`), non-blockingly drains unread kernel rx bytes so
 /// closing after an early HTTP 413/400/close response does not emit TCP `RST`, and closes.
 pub fn linger_close_now(&self)->bool{
  if self.closed.swap(true,Ordering::AcqRel){return false;}
  let handle=self.handle.load(Ordering::Acquire);
  self.direct_enabled.store(false,Ordering::Release);
  self.epollout_armed.store(false,Ordering::Release);
  self.close_io_refs();
  self.cancel_wheel_deadline(handle);
  {
   let mut state=lock_direct(&self.inner);
   state.reactor_read_busy=false;
   state.reactor_write_busy=false;
   state.partial_write_pending=false;
   self.sync_flags(&state);
   if let Some(mut stream)=state.stream.take(){
    if let Some(poller)=&self.poller{poller.deregister(stream.tcp(),handle);}
    let _=stream.shutdown(std::net::Shutdown::Write);
    let mut drain=[0u8;4096];
    for _ in 0..16{
     match stream.tcp().read(&mut drain){
      Ok(0)|Err(_)=>break,
      Ok(_)=>{}
     }
    }
    let _=stream.shutdown(std::net::Shutdown::Both);
    drop(stream);
   }
   state.slot_guard=None;
  }
  let _=self.wake_direct_reader(false,false);
  let _=self.wake_direct_writer(false,false);
  true
 }
 #[inline]
 pub fn is_closed(&self)->bool{self.closed.load(Ordering::Acquire)}
 #[inline]
 pub fn is_tls(&self)->bool{(self.flags.load(Ordering::Acquire)&FLAG_IS_TLS)!=0}
 pub fn poison_and_close_write(&self){
  let handle=self.handle.load(Ordering::Acquire);
  self.closed.store(true,Ordering::Release);
  self.closed_queue.push(handle);
  self.direct_enabled.store(false,Ordering::Release);
  self.close_io_refs();
  self.cancel_wheel_deadline(handle);
  {
   let mut state=lock_direct(&self.inner);
   state.partial_write_pending=false;
   state.write_poisoned=true;
   self.sync_flags(&state);
   if let Some(mut stream)=state.stream.take(){
    if let Some(poller)=&self.poller{poller.deregister(stream.tcp(),handle);}
    let _=stream.shutdown(std::net::Shutdown::Both);
    drop(stream);
   }
  }
  let _=self.wake_direct_reader(false,false);
  let _=self.wake_direct_writer(false,false);
 }
 #[inline]
 pub fn has_direct_reader(&self)->bool{
  self.armed_state.load(Ordering::Acquire)==READ_ARMED
 }
 pub fn cancel_direct_reader(&self){
  let handle=self.handle.load(Ordering::Acquire);
  if self.armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed).is_ok(){
   if let Some(poller)=&self.poller{poller.dec_armed(handle);}
  }
 }
 /// Lock-free wakeup of the armed direct reader WITHOUT taking any socket mutex
 /// or performing a `read()` syscall on the polling thread.
 pub fn wake_direct_reader(&self,readable:bool,timed_out:bool)->bool{
  let handle=self.handle.load(Ordering::Acquire);
  if readable&&self.tls_write_wants_read.swap(false,Ordering::AcqRel){
   let _=self.wake_direct_writer(true,false);
  }
  if !readable{
   if self.armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Acquire).is_err(){
    return false;
   }
   let ticket=DirectReadTicket{
    invocation:self.armed_invocation.load(Ordering::Acquire),
    ordinal:self.armed_ordinal.load(Ordering::Acquire),
   };
   if let Some(poller)=&self.poller{poller.dec_armed(handle);}
   self.fire_armed_hook(ticket,timed_out,false);
   return true;
  }
  loop{
   match self.armed_state.load(Ordering::Acquire){
    READ_ARMED=>{
     if self.armed_state.compare_exchange_weak(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Acquire).is_ok(){
      let ticket=DirectReadTicket{
       invocation:self.armed_invocation.load(Ordering::Acquire),
       ordinal:self.armed_ordinal.load(Ordering::Acquire),
      };
      if let Some(poller)=&self.poller{poller.dec_armed(handle);}
      self.fire_armed_hook(ticket,timed_out,true);
      return true;
     }
    }
    READ_IDLE=>{
     if self.armed_state.compare_exchange_weak(READ_IDLE,READ_READY,Ordering::AcqRel,Ordering::Relaxed).is_ok(){
      return false;
     }
    }
    _=>return false,
   }
  }
 }
 #[inline]
 pub fn has_direct_writer(&self)->bool{
  self.write_armed_state.load(Ordering::Acquire)==READ_ARMED
 }
 pub fn cancel_direct_writer(&self){
  let handle=self.handle.load(Ordering::Acquire);
  if self.write_armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed).is_ok(){
   if let Some(poller)=&self.poller{poller.dec_armed(handle);}
  }
  self.disarm_epollout(handle);
 }
 /// Lock-free wakeup of an armed direct writer on `EPOLLOUT` (or fallback/close).
 pub fn wake_direct_writer(&self,writable:bool,timed_out:bool)->bool{
  let handle=self.handle.load(Ordering::Acquire);
  if writable&&self.tls_read_wants_write.swap(false,Ordering::AcqRel){
   let _=self.wake_direct_reader(true,false);
  }
  if !writable{
   if self.write_armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Acquire).is_err(){
    return false;
   }
   let ticket=DirectReadTicket{
    invocation:self.write_invocation.load(Ordering::Acquire),
    ordinal:self.write_ordinal.load(Ordering::Acquire),
   };
   if let Some(poller)=&self.poller{poller.dec_armed(handle);}
   self.fire_armed_write_hook(ticket,timed_out,false);
   return true;
  }
  if self.write_armed_state.load(Ordering::Acquire)!=READ_ARMED{return false;}
  if self.write_armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Acquire).is_err(){
   return false;
  }
  let ticket=DirectReadTicket{
   invocation:self.write_invocation.load(Ordering::Acquire),
   ordinal:self.write_ordinal.load(Ordering::Acquire),
  };
  if let Some(poller)=&self.poller{poller.dec_armed(handle);}
  self.fire_armed_write_hook(ticket,timed_out,true);
  true
 }
 pub fn expire_direct_io(&self,now:Instant){
  let handle=self.handle.load(Ordering::Acquire);
  self.wheel_deadline.on_expired(instant_to_rel_ns(now));
  let now_ns=instant_to_rel_ns(now);
  let mut next_ns:u64=0;
  if self.armed_state.load(Ordering::Acquire)==READ_ARMED{
   let dl_ns=self.armed_deadline_ns.load(Ordering::Acquire);
   if dl_ns!=0{
    if now_ns>=dl_ns{
     if self.armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Acquire).is_ok(){
      let ticket=DirectReadTicket{
       invocation:self.armed_invocation.load(Ordering::Acquire),
       ordinal:self.armed_ordinal.load(Ordering::Acquire),
      };
      if let Some(poller)=&self.poller{poller.dec_armed(handle);}
      self.fire_armed_hook(ticket,true,false);
     }
    }else{
     next_ns=dl_ns;
    }
   }
  }
  if self.write_armed_state.load(Ordering::Acquire)==READ_ARMED{
   let dl_ns=self.write_deadline_ns.load(Ordering::Acquire);
   if dl_ns!=0{
    if now_ns>=dl_ns{
     if self.write_armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Acquire).is_ok(){
      let ticket=DirectReadTicket{
       invocation:self.write_invocation.load(Ordering::Acquire),
       ordinal:self.write_ordinal.load(Ordering::Acquire),
      };
      if let Some(poller)=&self.poller{poller.dec_armed(handle);}
      self.fire_armed_write_hook(ticket,true,false);
     }
    }else if next_ns==0||dl_ns<next_ns{
     next_ns=dl_ns;
    }
   }
  }
  if next_ns!=0&&!self.closed.load(Ordering::Acquire){
   self.ensure_wheel_deadline(handle,rel_ns_to_instant(next_ns),next_ns);
  }
 }
 #[inline]
 pub fn expire_direct_reader(&self,now:Instant){self.expire_direct_io(now);}
 pub fn set_owner(&self,actor_id:u64){
  self.owner_actor_id.store(actor_id,Ordering::Release);
  let _=self.wake_direct_reader(false,false);
  let _=self.wake_direct_writer(false,false);
 }
 pub fn set_direct_enabled(&self,enabled:bool){
  self.direct_enabled.store(enabled,Ordering::Release);
  if !enabled{
   let _=self.wake_direct_reader(false,false);
   let _=self.wake_direct_writer(false,false);
  }
 }
 /// Wrap remaining unsent bytes into a `PartialWrite` for Reactor fallback when a hard error
 /// or non-direct transition occurs after partial wire output.
 pub fn make_partial_write(self:&Arc<Self>,remaining:Vec<u8>,reported:usize)->PartialWrite{
  {
   let mut state=lock_direct(&self.inner);
   state.partial_write_pending=true;
   self.sync_flags(&state);
  }
  PartialWrite{
   direct:Arc::clone(self),
   bytes:remaining,
   offset:0,
   reported,
   handed_off:false,
  }
 }
 /// Lock-free full-duplex non-blocking TCP write with `EPOLLOUT` arming on Linux.
 /// Supports arbitrary payload sizes up to `max_bytes` (yielding cooperatively every `TURN_BYTES`),
 /// never registers with `mio`, and never copies remaining bytes on backpressure.
 /// Attempt a non-blocking framed/exact/delimited TCP read (`Exact`, `Line`, `Until`)
 /// on the owning Actor's worker thread, arming `DirectPoller` `EPOLLIN` + isolated
 /// per-shard I/O timing wheel on `WouldBlock` without touching `mio`.
 pub fn try_read_mode_or_arm<F>(
  &self,
  actor_id:u64,
  limit:usize,
  mode:&DirectReadMode,
  bytes:&mut Vec<u8>,
  deadline:Option<Instant>,
  ticket:DirectReadTicket,
  make_hook:F,
 )->DirectModeReadArm
 where F:FnOnce()->Arc<dyn DirectReadHook>{
  if actor_id==0||limit==0||limit>MAX_BYTES{return DirectModeReadArm::Fallback;}
  if let DirectReadMode::Until(delim)=mode{
   if delim.is_empty()||delim.len()>8{return DirectModeReadArm::Fallback;}
  }
  let Some(poller)=self.poller.as_ref() else{return DirectModeReadArm::Fallback;};
  let handle=self.handle.load(Ordering::Acquire);
  if handle==0{return DirectModeReadArm::Fallback;}
  if self.owner_actor_id.load(Ordering::Acquire)!=actor_id
   ||!self.direct_enabled.load(Ordering::Acquire)
   ||self.closed.load(Ordering::Acquire){
   return DirectModeReadArm::Fallback;
  }
  let mut state=lock_direct(&self.inner);
  if self.owner_actor_id.load(Ordering::Acquire)!=actor_id
   ||!self.direct_enabled.load(Ordering::Acquire)
   ||self.closed.load(Ordering::Acquire)
   ||state.reactor_read_busy
   ||state.stream.is_none(){
   return DirectModeReadArm::Fallback;
  }
  let run_step=|state:&mut DirectTcpState,bytes:&mut Vec<u8>|->io::Result<Progress>{
   let DirectTcpState{stream:Some(stream),buffer,..}=state else{return Err(closed());};
   let mut m=match mode{
    DirectReadMode::Exact=>Mode::Exact,
    DirectReadMode::Line=>Mode::Line,
    DirectReadMode::Until(d)=>Mode::Until(d.clone()),
   };
   read(stream,buffer,limit,&mut m,bytes)
  };
  let _=self.armed_state.compare_exchange(READ_READY,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed);
  match run_step(&mut state,bytes){
   Ok(Progress::Complete(Value::Bytes(out)))=>{self.sync_flags(&state);return DirectModeReadArm::Complete(Some(out));}
   Ok(Progress::Complete(Value::Frame(opt)))=>{self.sync_flags(&state);return DirectModeReadArm::Complete(opt);}
   Ok(Progress::Complete(_))=>unreachable!(),
   Ok(Progress::More)=>{self.sync_flags(&state);return DirectModeReadArm::More;}
   Err(error)=>{self.sync_flags(&state);drop(state);self.poison_and_close_write();return DirectModeReadArm::Err(error);}
   Ok(Progress::Blocked)=>{}
  }
  self.ensure_hook(actor_id,make_hook);
  self.armed_invocation.store(ticket.invocation,Ordering::Release);
  self.armed_ordinal.store(ticket.ordinal,Ordering::Release);
  let deadline_ns=deadline.map_or(0,instant_to_rel_ns);
  self.armed_deadline_ns.store(deadline_ns,Ordering::Release);
  if self.armed_state.compare_exchange(READ_IDLE,READ_ARMED,Ordering::SeqCst,Ordering::SeqCst).is_ok(){
   poller.inc_armed(handle);
   if let Some(dl)=deadline{self.ensure_wheel_deadline(handle,dl,deadline_ns);}
   match run_step(&mut state,bytes){
    Ok(Progress::Complete(Value::Bytes(out)))=>{
     if self.armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed).is_ok(){poller.dec_armed(handle);}
     self.sync_flags(&state);
     return DirectModeReadArm::Complete(Some(out));
    }
    Ok(Progress::Complete(Value::Frame(opt)))=>{
     if self.armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed).is_ok(){poller.dec_armed(handle);}
     self.sync_flags(&state);
     return DirectModeReadArm::Complete(opt);
    }
    Ok(Progress::Complete(_))=>unreachable!(),
    Ok(Progress::More)=>{
     if self.armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed).is_ok(){poller.dec_armed(handle);}
     self.sync_flags(&state);
     return DirectModeReadArm::More;
    }
    Err(error)=>{
     if self.armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed).is_ok(){poller.dec_armed(handle);}
     self.sync_flags(&state);
     drop(state);
     self.poison_and_close_write();
     return DirectModeReadArm::Err(error);
    }
    Ok(Progress::Blocked)=>{
     let wants_write=state.stream.as_ref().is_some_and(DirectStream::wants_write);
     if wants_write{
      self.tls_read_wants_write.store(true,Ordering::Release);
      self.arm_epollout_locked(&mut state,handle);
     }
     self.sync_flags(&state);
     drop(state);
     return DirectModeReadArm::Armed;
    }
   }
  }
  let _=self.armed_state.compare_exchange(READ_READY,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed);
  match run_step(&mut state,bytes){
   Ok(Progress::Complete(Value::Bytes(out)))=>{self.sync_flags(&state);DirectModeReadArm::Complete(Some(out))}
   Ok(Progress::Complete(Value::Frame(opt)))=>{self.sync_flags(&state);DirectModeReadArm::Complete(opt)}
   Ok(Progress::Complete(_))=>unreachable!(),
   Ok(Progress::More)=>{self.sync_flags(&state);DirectModeReadArm::More}
   Err(error)=>{self.sync_flags(&state);drop(state);self.poison_and_close_write();DirectModeReadArm::Err(error)}
   Ok(Progress::Blocked)=>{
    if self.armed_state.compare_exchange(READ_IDLE,READ_ARMED,Ordering::SeqCst,Ordering::SeqCst).is_ok(){
     let wants_write=state.stream.as_ref().is_some_and(DirectStream::wants_write);
     if wants_write{
      self.tls_read_wants_write.store(true,Ordering::Release);
      self.arm_epollout_locked(&mut state,handle);
     }
     poller.inc_armed(handle);
     if let Some(dl)=deadline{self.ensure_wheel_deadline(handle,dl,deadline_ns);}
     self.sync_flags(&state);
     drop(state);
     DirectModeReadArm::Armed
    }else{
     self.sync_flags(&state);
     DirectModeReadArm::More
    }
   }
  }
 }
 pub fn try_write_or_arm<F,A>(&self,actor_id:u64,bytes:&[u8],mut offset:usize,max_bytes:usize,ticket:DirectReadTicket,make_hook:F,on_before_arm:A)->DirectWriteArm
 where F:FnOnce()->Arc<dyn DirectReadHook>,A:FnOnce()->Option<Instant>
 {
  let cap=max_bytes.min(MAX_BYTES);
  if actor_id==0||bytes.len()>cap||offset>bytes.len(){return DirectWriteArm::Fallback{written:offset};}
  if offset==bytes.len()&&!self.tls_flush_pending.load(Ordering::Acquire){return DirectWriteArm::Complete(bytes.len() as u64);}
  if self.owner_actor_id.load(Ordering::Acquire)!=actor_id
   ||!self.direct_enabled.load(Ordering::Acquire)
   ||self.closed.load(Ordering::Acquire){return DirectWriteArm::Fallback{written:offset};}
  #[cfg(target_os="linux")]
  {
   const WRITE_BLOCKED:u8=FLAG_REACTOR_WRITE_BUSY|FLAG_PARTIAL_WRITE_PENDING|FLAG_WRITE_POISONED;
   let f=self.flags.load(Ordering::Acquire);
   if (f&WRITE_BLOCKED)!=0
    ||self.write_armed_state.load(Ordering::Acquire)==READ_ARMED
    ||self.poller.is_none(){
    return DirectWriteArm::Fallback{written:offset};
   }
   if (f&FLAG_IS_TLS)!=0{
    return self.try_write_tls_or_arm(actor_id,bytes,offset,ticket,make_hook,on_before_arm);
   }
   let Some(fd)=self.acquire_io_ref() else{return DirectWriteArm::Fallback{written:offset};};
   if self.owner_actor_id.load(Ordering::Acquire)!=actor_id
    ||!self.direct_enabled.load(Ordering::Acquire)
    ||self.closed.load(Ordering::Acquire)
    ||(self.flags.load(Ordering::Acquire)&WRITE_BLOCKED)!=0
    ||self.write_armed_state.load(Ordering::Acquire)==READ_ARMED
   {
    self.release_io_ref();
    return DirectWriteArm::Fallback{written:offset};
   }
   let mut make_hook=Some(make_hook);
   let mut on_before_arm=Some(on_before_arm);
   let mut cached_deadline:Option<Instant>=None;
   let handle=self.handle.load(Ordering::Acquire);
   let turn_limit=(offset.saturating_add(DIRECT_WRITE_TURN_BYTES)).min(bytes.len());
   let mut calls=0usize;
   while offset<turn_limit&&calls<32{
    if self.write_armed_state.load(Ordering::Relaxed)==READ_READY{
     let _=self.write_armed_state.compare_exchange(READ_READY,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed);
    }
    let n=unsafe{libc::send(fd,bytes[offset..turn_limit].as_ptr() as *const libc::c_void,turn_limit-offset,libc::MSG_DONTWAIT|libc::MSG_NOSIGNAL)};
    if n>0{
     offset+=n as usize;
     calls+=1;
     if offset==bytes.len(){
      if self.epollout_armed.load(Ordering::Relaxed)&&self.epollout_armed.swap(false,Ordering::AcqRel){
       if let Some(poller)=&self.poller{poller.set_write_interest(fd,handle,false);}
      }
      self.release_io_ref();
      return DirectWriteArm::Complete(bytes.len() as u64);
     }
    }else if n==0{
     self.release_io_ref();
     return DirectWriteArm::Fallback{written:offset};
    }else{
     let err=io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO);
     if err==libc::EINTR{continue;}
     if err==libc::EAGAIN||err==libc::EWOULDBLOCK{
      if let Some(mk)=make_hook.take(){self.ensure_hook(actor_id,mk);}
      if let Some(arm)=on_before_arm.take(){cached_deadline=arm();}
      let deadline=cached_deadline;
      self.write_invocation.store(ticket.invocation,Ordering::Relaxed);
      self.write_ordinal.store(ticket.ordinal,Ordering::Relaxed);
      let dl_ns=deadline.map_or(0,instant_to_rel_ns);
      self.write_deadline_ns.store(dl_ns,Ordering::Relaxed);
      if let Some(poller)=&self.poller{poller.inc_armed(handle);}
      match self.write_armed_state.compare_exchange(READ_IDLE,READ_ARMED,Ordering::SeqCst,Ordering::SeqCst){
       Ok(_)=>{
        if let Some(dl)=deadline{self.ensure_wheel_deadline(handle,dl,dl_ns);}
        // Arm EPOLLOUT on-demand on first EAGAIN so normal read-heavy / keep-alive sockets
        // never suffer spurious EPOLLOUT wakeups from peer TCP ACKs.
        if !self.epollout_armed.load(Ordering::Relaxed)&&!self.epollout_armed.swap(true,Ordering::AcqRel){
         if let Some(poller)=&self.poller{poller.set_write_interest(fd,handle,true);}
        }
        // Dekker edge-triggered double-check: if kernel buffer drained between EAGAIN
        // and READ_ARMED/EPOLLOUT, retry send once so we can never miss an EPOLLOUT edge.
        let retry=unsafe{libc::send(fd,bytes[offset..turn_limit].as_ptr() as *const libc::c_void,turn_limit-offset,libc::MSG_DONTWAIT|libc::MSG_NOSIGNAL)};
        if retry>0{
         if self.write_armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed).is_ok(){
          if let Some(poller)=&self.poller{poller.dec_armed(handle);}
         }
         offset+=retry as usize;
         calls+=1;
         if offset==bytes.len(){
          if self.epollout_armed.load(Ordering::Relaxed)&&self.epollout_armed.swap(false,Ordering::AcqRel){
           if let Some(poller)=&self.poller{poller.set_write_interest(fd,handle,false);}
          }
          self.release_io_ref();
          return DirectWriteArm::Complete(bytes.len() as u64);
         }
         continue;
        }
        if retry<0{
         let rerr=io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO);
         if rerr==libc::EAGAIN||rerr==libc::EWOULDBLOCK{
          self.release_io_ref();
          return DirectWriteArm::Armed{written:offset};
         }
         if rerr==libc::EINTR{
          if self.write_armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed).is_ok(){
           if let Some(poller)=&self.poller{poller.dec_armed(handle);}
          }
          continue;
         }
         if self.write_armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed).is_ok(){
          if let Some(poller)=&self.poller{poller.dec_armed(handle);}
         }
         self.release_io_ref();
         return DirectWriteArm::Fallback{written:offset};
        }
        // retry == 0
        if self.write_armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed).is_ok(){
         if let Some(poller)=&self.poller{poller.dec_armed(handle);}
        }
        self.release_io_ref();
        return DirectWriteArm::Fallback{written:offset};
       }
       Err(_)=>{
        if let Some(poller)=&self.poller{poller.dec_armed(handle);}
        self.release_io_ref();
        return DirectWriteArm::Fallback{written:offset};
       }
      }
     }
     self.release_io_ref();
     return DirectWriteArm::Fallback{written:offset};
    }
   }
   self.release_io_ref();
   if offset==bytes.len(){DirectWriteArm::Complete(bytes.len() as u64)}
   else{DirectWriteArm::More{written:offset}}
  }
  #[cfg(not(target_os="linux"))]
  {
   const WRITE_BLOCKED:u8=FLAG_REACTOR_WRITE_BUSY|FLAG_PARTIAL_WRITE_PENDING|FLAG_WRITE_POISONED;
   let f=self.flags.load(Ordering::Acquire);
   if (f&WRITE_BLOCKED)!=0
    ||self.write_armed_state.load(Ordering::Acquire)==READ_ARMED
    ||self.poller.is_none(){
    return DirectWriteArm::Fallback{written:offset};
   }
   if (f&FLAG_IS_TLS)!=0{
    return self.try_write_tls_or_arm(actor_id,bytes,offset,ticket,make_hook,on_before_arm);
   }
   let mut state=lock_direct(&self.inner);
   if self.owner_actor_id.load(Ordering::Acquire)!=actor_id
    ||!self.direct_enabled.load(Ordering::Acquire)
    ||self.closed.load(Ordering::Acquire)
    ||state.reactor_write_busy
    ||state.partial_write_pending
    ||state.write_poisoned
    ||self.write_armed_state.load(Ordering::Acquire)==READ_ARMED
    ||state.stream.is_none()
   {
    return DirectWriteArm::Fallback{written:offset};
   }
   let mut make_hook=Some(make_hook);
   let mut on_before_arm=Some(on_before_arm);
   let mut cached_deadline:Option<Instant>=None;
   let handle=self.handle.load(Ordering::Acquire);
   let turn_limit=(offset.saturating_add(DIRECT_WRITE_TURN_BYTES)).min(bytes.len());
   let mut calls=0usize;
   while offset<turn_limit&&calls<32{
    if self.write_armed_state.load(Ordering::Relaxed)==READ_READY{
     let _=self.write_armed_state.compare_exchange(READ_READY,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed);
    }
    let stream=state.stream.as_mut().unwrap();
    match stream.write(&bytes[offset..turn_limit]){
     Ok(0)=>return DirectWriteArm::Fallback{written:offset},
     Ok(n)=>{
      offset+=n;
      calls+=1;
      if offset==bytes.len(){
       self.disarm_epollout_locked(&mut state,handle);
       return DirectWriteArm::Complete(bytes.len() as u64);
      }
     }
     Err(e) if e.kind()==io::ErrorKind::Interrupted=>continue,
     Err(e) if e.kind()==io::ErrorKind::WouldBlock=>{
      if let Some(mk)=make_hook.take(){self.ensure_hook(actor_id,mk);}
      if let Some(arm)=on_before_arm.take(){cached_deadline=arm();}
      let deadline=cached_deadline;
      self.write_invocation.store(ticket.invocation,Ordering::Relaxed);
      self.write_ordinal.store(ticket.ordinal,Ordering::Relaxed);
      let dl_ns=deadline.map_or(0,instant_to_rel_ns);
      self.write_deadline_ns.store(dl_ns,Ordering::Relaxed);
      if let Some(poller)=&self.poller{poller.inc_armed(handle);}
      match self.write_armed_state.compare_exchange(READ_IDLE,READ_ARMED,Ordering::SeqCst,Ordering::SeqCst){
       Ok(_)=>{
        if let Some(dl)=deadline{self.ensure_wheel_deadline(handle,dl,dl_ns);}
        self.arm_epollout_locked(&mut state,handle);
        let stream=state.stream.as_mut().unwrap();
        match stream.write(&bytes[offset..turn_limit]){
         Ok(n) if n>0=>{
          if self.write_armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed).is_ok(){
           if let Some(poller)=&self.poller{poller.dec_armed(handle);}
          }
          offset+=n;
          calls+=1;
          if offset==bytes.len(){
           self.disarm_epollout_locked(&mut state,handle);
           return DirectWriteArm::Complete(bytes.len() as u64);
          }
          continue;
         }
         Err(rerr) if rerr.kind()==io::ErrorKind::WouldBlock=>{
          return DirectWriteArm::Armed{written:offset};
         }
         Err(rerr) if rerr.kind()==io::ErrorKind::Interrupted=>{
          if self.write_armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed).is_ok(){
           if let Some(poller)=&self.poller{poller.dec_armed(handle);}
          }
          continue;
         }
         _=>{
          if self.write_armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed).is_ok(){
           if let Some(poller)=&self.poller{poller.dec_armed(handle);}
          }
          return DirectWriteArm::Fallback{written:offset};
         }
        }
       }
       Err(_)=>{
        if let Some(poller)=&self.poller{poller.dec_armed(handle);}
        return DirectWriteArm::Fallback{written:offset};
       }
      }
     }
     Err(_)=>return DirectWriteArm::Fallback{written:offset},
    }
   }
   if offset==bytes.len(){DirectWriteArm::Complete(bytes.len() as u64)}
   else{DirectWriteArm::More{written:offset}}
  }
 }
 fn try_write_tls_or_arm<F,A>(&self,actor_id:u64,bytes:&[u8],mut offset:usize,ticket:DirectReadTicket,make_hook:F,on_before_arm:A)->DirectWriteArm
 where F:FnOnce()->Arc<dyn DirectReadHook>,A:FnOnce()->Option<Instant>
 {
  enum TlsArm{Armed,Retry,Fallback}
  let mut state=lock_direct(&self.inner);
  if self.owner_actor_id.load(Ordering::Acquire)!=actor_id
   ||!self.direct_enabled.load(Ordering::Acquire)
   ||self.closed.load(Ordering::Acquire)
   ||state.reactor_write_busy
   ||state.partial_write_pending
   ||state.write_poisoned
   ||self.write_armed_state.load(Ordering::Acquire)==READ_ARMED
   ||state.stream.is_none()
  {
   return DirectWriteArm::Fallback{written:offset};
  }
  let handle=self.handle.load(Ordering::Acquire);
  let turn_limit=(offset.saturating_add(DIRECT_WRITE_TURN_BYTES)).min(bytes.len());
  let mut make_hook=Some(make_hook);
  let mut on_before_arm=Some(on_before_arm);
  let mut cached_deadline:Option<Instant>=None;
  let arm_tls_write=|state:&mut DirectTcpState,make_hook:&mut Option<F>,on_before_arm:&mut Option<A>,cached_deadline:&mut Option<Instant>|->TlsArm{
   // On an established rustls session, `conn.wants_read()` is always true;
   // only gate writes on read readiness while the TLS handshake is active.
   let handshaking=state.stream.as_ref().is_some_and(DirectStream::is_handshaking);
   let wants_read=handshaking&&state.stream.as_ref().is_some_and(DirectStream::wants_read);
   let wants_write=state.stream.as_ref().is_some_and(DirectStream::wants_write);
   if let Some(mk)=make_hook.take(){self.ensure_hook(actor_id,mk);}
   if let Some(arm)=on_before_arm.take(){*cached_deadline=arm();}
   let deadline=*cached_deadline;
   self.write_invocation.store(ticket.invocation,Ordering::Relaxed);
   self.write_ordinal.store(ticket.ordinal,Ordering::Relaxed);
   let dl_ns=deadline.map_or(0,instant_to_rel_ns);
   self.write_deadline_ns.store(dl_ns,Ordering::Relaxed);
   if wants_read{self.tls_write_wants_read.store(true,Ordering::Release);}
   if let Some(poller)=&self.poller{poller.inc_armed(handle);}
   match self.write_armed_state.compare_exchange(READ_IDLE,READ_ARMED,Ordering::SeqCst,Ordering::SeqCst){
    Ok(_)=>{
     if let Some(dl)=deadline{self.ensure_wheel_deadline(handle,dl,dl_ns);}
     if wants_write||!wants_read{self.arm_epollout_locked(state,handle);}
     // Dekker edge-triggered double-check: if kernel send buffer drained between
     // WouldBlock and READ_ARMED/EPOLLOUT, retry flush once so an EPOLLOUT edge
     // can never be missed.
     if !wants_read{
      let stream=state.stream.as_mut().unwrap();
      match stream.flush_nonblocking(){
       Ok(())=>{
        self.tls_flush_pending.store(false,Ordering::Release);
        if self.write_armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed).is_ok(){
         if let Some(poller)=&self.poller{poller.dec_armed(handle);}
        }
        return TlsArm::Retry;
       }
       Err(e) if e.kind()==io::ErrorKind::WouldBlock=>{}
       Err(e) if e.kind()==io::ErrorKind::Interrupted=>{
        if self.write_armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed).is_ok(){
         if let Some(poller)=&self.poller{poller.dec_armed(handle);}
        }
        return TlsArm::Retry;
       }
       Err(_)=>{
        if self.write_armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed).is_ok(){
         if let Some(poller)=&self.poller{poller.dec_armed(handle);}
        }
        return TlsArm::Fallback;
       }
      }
     }
     TlsArm::Armed
    }
    Err(READ_READY)=>{
     if let Some(poller)=&self.poller{poller.dec_armed(handle);}
     let _=self.write_armed_state.compare_exchange(READ_READY,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed);
     TlsArm::Retry
    }
    Err(_)=>{
     if let Some(poller)=&self.poller{poller.dec_armed(handle);}
     TlsArm::Fallback
    }
   }
  };
  let mut calls=0usize;
  while offset<turn_limit&&calls<32{
   if self.write_armed_state.load(Ordering::Relaxed)==READ_READY{
    let _=self.write_armed_state.compare_exchange(READ_READY,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed);
   }
   let stream=state.stream.as_mut().unwrap();
   match stream.write_nonblocking(&bytes[offset..turn_limit]){
    Ok(0)=>return DirectWriteArm::Fallback{written:offset},
    Ok(n)=>{
     offset+=n;
     calls+=1;
     self.tls_flush_pending.store(true,Ordering::Release);
    }
    Err(e) if e.kind()==io::ErrorKind::Interrupted=>continue,
    Err(e) if e.kind()==io::ErrorKind::WouldBlock=>{
     match arm_tls_write(&mut state,&mut make_hook,&mut on_before_arm,&mut cached_deadline){
      TlsArm::Armed=>return DirectWriteArm::Armed{written:offset},
      TlsArm::Retry=>continue,
      TlsArm::Fallback=>return DirectWriteArm::Fallback{written:offset},
     }
    }
    Err(_)=>return DirectWriteArm::Fallback{written:offset},
   }
  }
  loop{
   if self.write_armed_state.load(Ordering::Relaxed)==READ_READY{
    let _=self.write_armed_state.compare_exchange(READ_READY,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed);
   }
   let stream=state.stream.as_mut().unwrap();
   match stream.flush_nonblocking(){
    Ok(())=>{
     self.tls_flush_pending.store(false,Ordering::Release);
     if offset==bytes.len()&&!self.tls_read_wants_write.load(Ordering::Acquire){
      self.disarm_epollout_locked(&mut state,handle);
     }
     drop(state);
     if offset==bytes.len(){
      return DirectWriteArm::Complete(bytes.len() as u64);
     }
     return DirectWriteArm::More{written:offset};
    }
    Err(e) if e.kind()==io::ErrorKind::Interrupted=>continue,
    Err(e) if e.kind()==io::ErrorKind::WouldBlock=>{
     self.tls_flush_pending.store(true,Ordering::Release);
     match arm_tls_write(&mut state,&mut make_hook,&mut on_before_arm,&mut cached_deadline){
      TlsArm::Armed=>return DirectWriteArm::Armed{written:offset},
      TlsArm::Retry=>continue,
      TlsArm::Fallback=>return DirectWriteArm::Fallback{written:offset},
     }
    }
    Err(_)=>return DirectWriteArm::Fallback{written:offset},
   }
  }
 }
 /// Zero-copy callback variant of `try_read_or_arm`: on Linux steady-state,
 /// executes `recv(MSG_DONTWAIT)` and arms the `pollDesc` state machine with
 /// ZERO socket mutex locks and ZERO heap allocations.
 pub fn try_read_or_arm_with<R,F,A,C>(&self,actor_id:u64,limit:usize,ticket:DirectReadTicket,make_hook:F,on_before_arm:A,consume:C)->DirectReadArmWith<R>
 where F:FnOnce()->Arc<dyn DirectReadHook>,A:FnOnce()->Option<Instant>,C:FnOnce(&[u8])->R
 {
  if limit==0||limit>MAX_BYTES||actor_id==0{return DirectReadArmWith::Fallback;}
  if self.owner_actor_id.load(Ordering::Acquire)!=actor_id
   ||!self.direct_enabled.load(Ordering::Acquire)
   ||self.closed.load(Ordering::Acquire){return DirectReadArmWith::Fallback;}
  let mut make_hook=Some(make_hook);
  let mut on_before_arm=Some(on_before_arm);
  let mut armed_deadline:Option<Instant>=None;
  let mut consume=Some(consume);
  #[cfg(target_os="linux")]
  {
   let f=self.flags.load(Ordering::Acquire);
   if (f&(FLAG_REACTOR_READ_BUSY|FLAG_BUFFER_NON_EMPTY|FLAG_IS_TLS))==0{
    if let Some(fd)=self.acquire_io_ref(){
     let f2=self.flags.load(Ordering::Acquire);
     if self.owner_actor_id.load(Ordering::Acquire)==actor_id
      &&self.direct_enabled.load(Ordering::Acquire)
      &&!self.closed.load(Ordering::Acquire)
      &&(f2&(FLAG_REACTOR_READ_BUSY|FLAG_BUFFER_NON_EMPTY|FLAG_IS_TLS))==0
      &&self.armed_state.load(Ordering::Acquire)!=READ_ARMED
     {
      let read_cap=limit.min(65536);
      let handle=self.handle.load(Ordering::Acquire);
      loop{
       if self.armed_state.load(Ordering::Relaxed)==READ_READY{
        let _=self.armed_state.compare_exchange(READ_READY,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed);
       }
       let res:Result<R,i32>=DIRECT_READ_SCRATCH.with(|cell|{
        let mut scratch=cell.borrow_mut();
        let n=unsafe{libc::recv(fd,scratch.as_mut_ptr() as *mut libc::c_void,read_cap,libc::MSG_DONTWAIT)};
        if n>=0{
         Ok(consume.take().unwrap()(&scratch[..n as usize]))
        }else{
         Err(io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO))
        }
       });
       match res{
        Ok(out)=>{
         self.release_io_ref();
         return DirectReadArmWith::Immediate(out);
        }
        Err(libc::EINTR)=>continue,
        Err(err) if err==libc::EAGAIN||err==libc::EWOULDBLOCK=>{
         if let Some(mk)=make_hook.take(){self.ensure_hook(actor_id,mk);}
         if let Some(arm)=on_before_arm.take(){armed_deadline=arm();}
         self.armed_invocation.store(ticket.invocation,Ordering::Relaxed);
         self.armed_ordinal.store(ticket.ordinal,Ordering::Relaxed);
         let dl_ns=armed_deadline.map_or(0,instant_to_rel_ns);
         self.armed_deadline_ns.store(dl_ns,Ordering::Relaxed);
         if let Some(poller)=&self.poller{poller.inc_armed(handle);}
         match self.armed_state.compare_exchange(READ_IDLE,READ_ARMED,Ordering::AcqRel,Ordering::Acquire){
          Ok(_)=>{
           if let Some(dl)=armed_deadline{self.ensure_wheel_deadline(handle,dl,dl_ns);}
           self.release_io_ref();
           return DirectReadArmWith::Armed;
          }
          Err(READ_READY)=>{
           if let Some(poller)=&self.poller{poller.dec_armed(handle);}
           continue;
          }
          Err(_)=>{
           if let Some(poller)=&self.poller{poller.dec_armed(handle);}
           self.release_io_ref();
           return DirectReadArmWith::Fallback;
          }
         }
        }
        Err(_)=>{
         self.release_io_ref();
         return DirectReadArmWith::Fallback;
        }
       }
      }
     }
     self.release_io_ref();
    }
   }
  }
  let mut state=lock_direct(&self.inner);
  if self.owner_actor_id.load(Ordering::Acquire)!=actor_id
   ||!self.direct_enabled.load(Ordering::Acquire)
   ||self.closed.load(Ordering::Acquire)
   ||state.reactor_read_busy
   ||self.armed_state.load(Ordering::Acquire)==READ_ARMED{return DirectReadArmWith::Fallback;}
  if state.stream.is_none(){return DirectReadArmWith::Fallback;}
  if !state.buffer.is_empty(){
   let count=limit.min(state.buffer.len()).min(TURN_BYTES);
   let out=consume.take().unwrap()(&state.buffer.as_slice()[..count]);
   state.buffer.consume(count);
   self.sync_flags(&state);
   return DirectReadArmWith::Immediate(out);
  }
  let read_cap=limit.min(65536);
  let handle=self.handle.load(Ordering::Acquire);
  let is_tls=state.stream.as_ref().is_some_and(DirectStream::is_tls);
  loop{
   let _=self.armed_state.compare_exchange(READ_READY,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed);
   let res:io::Result<R>=DIRECT_READ_SCRATCH.with(|cell|{
    let mut scratch=cell.borrow_mut();
    let stream=state.stream.as_mut().unwrap();
    let mut filled=stream.read_nonblocking(&mut scratch[..read_cap])?;
    if is_tls&&filled>0&&filled<read_cap{
     while filled<read_cap{
      match stream.read_nonblocking(&mut scratch[filled..read_cap]){
       Ok(0)=>break,
       Ok(n)=>filled+=n,
       Err(e) if e.kind()==io::ErrorKind::Interrupted=>continue,
       Err(e) if e.kind()==io::ErrorKind::WouldBlock=>break,
       Err(_)=>break,
      }
     }
    }
    Ok(consume.take().unwrap()(&scratch[..filled]))
   });
   match res{
    Ok(out)=>return DirectReadArmWith::Immediate(out),
    Err(e) if e.kind()==io::ErrorKind::Interrupted=>continue,
    Err(e) if e.kind()==io::ErrorKind::WouldBlock=>{
     state.buffer.shrink_if_empty();
     self.sync_flags(&state);
     if let Some(mk)=make_hook.take(){self.ensure_hook(actor_id,mk);}
     if let Some(arm)=on_before_arm.take(){armed_deadline=arm();}
     self.armed_invocation.store(ticket.invocation,Ordering::Relaxed);
     self.armed_ordinal.store(ticket.ordinal,Ordering::Relaxed);
     let dl_ns=armed_deadline.map_or(0,instant_to_rel_ns);
     self.armed_deadline_ns.store(dl_ns,Ordering::Relaxed);
     if let Some(poller)=&self.poller{poller.inc_armed(handle);}
     match self.armed_state.compare_exchange(READ_IDLE,READ_ARMED,Ordering::AcqRel,Ordering::Acquire){
      Ok(_)=>{
       let wants_write=state.stream.as_ref().is_some_and(DirectStream::wants_write);
       if wants_write{
        self.tls_read_wants_write.store(true,Ordering::Release);
        self.arm_epollout_locked(&mut state,handle);
       }
       drop(state);
       if let Some(dl)=armed_deadline{self.ensure_wheel_deadline(handle,dl,dl_ns);}
       return DirectReadArmWith::Armed;
      }
      Err(READ_READY)=>{
       if let Some(poller)=&self.poller{poller.dec_armed(handle);}
       continue;
      }
      Err(_)=>{
       if let Some(poller)=&self.poller{poller.dec_armed(handle);}
       return DirectReadArmWith::Fallback;
      }
     }
    }
    Err(_)=>return DirectReadArmWith::Fallback,
   }
  }
 }
 /// Push unread bytes back to the front of `DirectTcp`'s internal buffer when
 /// transitioning an active socket with a backpressured chunk back to passive mode.
 pub fn stash_unread(&self,prefix:&[u8]){
  if prefix.is_empty(){return;}
  let mut state=lock_direct(&self.inner);
  state.buffer.push_front_slice(prefix);
  self.sync_flags(&state);
 }
 /// Active-mode non-blocking read or readiness arming on `DirectPoller`.
 /// Distinguishes hard kernel I/O errors (`IoError`) from busy/closed `Fallback`
 /// so `TcpEvent(socket, 3, err_bytes)` is never silently dropped.
 pub fn try_read_or_arm_active<R,F,C>(&self,actor_id:u64,limit:usize,ticket:DirectReadTicket,make_hook:F,consume:C)->DirectReadActiveOutcome<R>
 where F:FnOnce()->Arc<dyn DirectReadHook>,C:FnOnce(&[u8])->R
 {
  if limit==0||limit>MAX_BYTES||actor_id==0{return DirectReadActiveOutcome::Fallback;}
  if self.owner_actor_id.load(Ordering::Acquire)!=actor_id
   ||!self.direct_enabled.load(Ordering::Acquire)
   ||self.closed.load(Ordering::Acquire){return DirectReadActiveOutcome::Fallback;}
  let mut make_hook=Some(make_hook);
  let mut consume=Some(consume);
  #[cfg(target_os="linux")]
  {
   let f=self.flags.load(Ordering::Acquire);
   if (f&(FLAG_REACTOR_READ_BUSY|FLAG_BUFFER_NON_EMPTY|FLAG_IS_TLS))==0{
    if let Some(fd)=self.acquire_io_ref(){
     let f2=self.flags.load(Ordering::Acquire);
     if self.owner_actor_id.load(Ordering::Acquire)==actor_id
      &&self.direct_enabled.load(Ordering::Acquire)
      &&!self.closed.load(Ordering::Acquire)
      &&(f2&(FLAG_REACTOR_READ_BUSY|FLAG_BUFFER_NON_EMPTY|FLAG_IS_TLS))==0
      &&self.armed_state.load(Ordering::Acquire)!=READ_ARMED
     {
      let read_cap=limit.min(65536);
      let handle=self.handle.load(Ordering::Acquire);
      loop{
       if self.armed_state.load(Ordering::Relaxed)==READ_READY{
        let _=self.armed_state.compare_exchange(READ_READY,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed);
       }
       let res:Result<R,io::Error>=DIRECT_READ_SCRATCH.with(|cell|{
        let mut scratch=cell.borrow_mut();
        let n=unsafe{libc::recv(fd,scratch.as_mut_ptr() as *mut libc::c_void,read_cap,libc::MSG_DONTWAIT)};
        if n>=0{
         Ok(consume.take().unwrap()(&scratch[..n as usize]))
        }else{
         Err(io::Error::last_os_error())
        }
       });
       match res{
        Ok(out)=>{
         self.release_io_ref();
         return DirectReadActiveOutcome::Immediate(out);
        }
        Err(e) if e.kind()==io::ErrorKind::Interrupted=>continue,
        Err(e) if e.kind()==io::ErrorKind::WouldBlock=>{
         if let Some(mk)=make_hook.take(){self.ensure_hook(actor_id,mk);}
         self.armed_invocation.store(ticket.invocation,Ordering::Relaxed);
         self.armed_ordinal.store(ticket.ordinal,Ordering::Relaxed);
         self.armed_deadline_ns.store(0,Ordering::Relaxed);
         if let Some(poller)=&self.poller{poller.inc_armed(handle);}
         match self.armed_state.compare_exchange(READ_IDLE,READ_ARMED,Ordering::AcqRel,Ordering::Acquire){
          Ok(_)=>{
           self.release_io_ref();
           return DirectReadActiveOutcome::Armed;
          }
          Err(READ_READY)=>{
           if let Some(poller)=&self.poller{poller.dec_armed(handle);}
           continue;
          }
          Err(_)=>{
           if let Some(poller)=&self.poller{poller.dec_armed(handle);}
           self.release_io_ref();
           return DirectReadActiveOutcome::Fallback;
          }
         }
        }
        Err(e)=>{
         self.release_io_ref();
         return DirectReadActiveOutcome::IoError(e.to_string());
        }
       }
      }
     }
     self.release_io_ref();
    }
   }
  }
  let mut state=lock_direct(&self.inner);
  if self.owner_actor_id.load(Ordering::Acquire)!=actor_id
   ||!self.direct_enabled.load(Ordering::Acquire)
   ||self.closed.load(Ordering::Acquire)
   ||state.reactor_read_busy
   ||self.armed_state.load(Ordering::Acquire)==READ_ARMED{return DirectReadActiveOutcome::Fallback;}
  if state.stream.is_none(){return DirectReadActiveOutcome::Fallback;}
  if !state.buffer.is_empty(){
   let count=limit.min(state.buffer.len()).min(TURN_BYTES);
   let out=consume.take().unwrap()(&state.buffer.as_slice()[..count]);
   state.buffer.consume(count);
   self.sync_flags(&state);
   return DirectReadActiveOutcome::Immediate(out);
  }
  let read_cap=limit.min(65536);
  let handle=self.handle.load(Ordering::Acquire);
  loop{
   let _=self.armed_state.compare_exchange(READ_READY,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed);
   let res:io::Result<R>=DIRECT_READ_SCRATCH.with(|cell|{
    let mut scratch=cell.borrow_mut();
    let stream=state.stream.as_mut().unwrap();
    let filled=stream.read_nonblocking(&mut scratch[..read_cap])?;
    Ok(consume.take().unwrap()(&scratch[..filled]))
   });
   match res{
    Ok(out)=>return DirectReadActiveOutcome::Immediate(out),
    Err(e) if e.kind()==io::ErrorKind::Interrupted=>continue,
    Err(e) if e.kind()==io::ErrorKind::WouldBlock=>{
     state.buffer.shrink_if_empty();
     self.sync_flags(&state);
     if let Some(mk)=make_hook.take(){self.ensure_hook(actor_id,mk);}
     self.armed_invocation.store(ticket.invocation,Ordering::Relaxed);
     self.armed_ordinal.store(ticket.ordinal,Ordering::Relaxed);
     self.armed_deadline_ns.store(0,Ordering::Relaxed);
     if let Some(poller)=&self.poller{poller.inc_armed(handle);}
     match self.armed_state.compare_exchange(READ_IDLE,READ_ARMED,Ordering::AcqRel,Ordering::Acquire){
      Ok(_)=>return DirectReadActiveOutcome::Armed,
      Err(READ_READY)=>{
       if let Some(poller)=&self.poller{poller.dec_armed(handle);}
       continue;
      }
      Err(_)=>{
       if let Some(poller)=&self.poller{poller.dec_armed(handle);}
       return DirectReadActiveOutcome::Fallback;
      }
     }
    }
    Err(e)=>return DirectReadActiveOutcome::IoError(e.to_string()),
   }
  }
 }
 /// Try a non-blocking raw read; if `WouldBlock`, atomically arm a reusable
 /// direct-read hook with zero per-call heap allocations.
 pub fn try_read_or_arm<F>(&self,actor_id:u64,limit:usize,deadline:Option<Instant>,ticket:DirectReadTicket,make_hook:F)->DirectReadArm
 where F:FnOnce()->Arc<dyn DirectReadHook>
 {
  match self.try_read_or_arm_with(actor_id,limit,ticket,make_hook,||deadline,|b|b.to_vec()){
   DirectReadArmWith::Immediate(v)=>DirectReadArm::Immediate(v),
   DirectReadArmWith::Armed=>DirectReadArm::Armed,
   DirectReadArmWith::Fallback=>DirectReadArm::Fallback,
  }
 }
 /// Synchronize with any in-flight worker fast-path call on this socket.
 pub fn fence(&self){
  let _guard=lock_direct(&self.inner);
  let mut spins=0u32;
  while (self.io_refs.load(Ordering::Acquire)&!IO_CLOSED_BIT)!=0{
   if spins<64{std::hint::spin_loop();spins+=1;}else{std::thread::yield_now();}
  }
 }
 /// Attempt a non-blocking raw TCP read on the controller's worker thread.
 /// Returns `Some(bytes)` (empty on clean EOF) if completed immediately;
 /// `None` if it would block, errored, or is not eligible (fall back to Reactor).
 pub fn try_read_raw(&self,actor_id:u64,limit:usize,brief_retry_us:u64)->Option<Vec<u8>>{
  if limit==0||limit>MAX_BYTES||actor_id==0{return None;}
  if self.owner_actor_id.load(Ordering::Acquire)!=actor_id
   ||!self.direct_enabled.load(Ordering::Acquire)
   ||self.closed.load(Ordering::Acquire){return None;}
  let Ok(mut state)=self.inner.try_lock() else{return None;};
  if self.owner_actor_id.load(Ordering::Acquire)!=actor_id
   ||!self.direct_enabled.load(Ordering::Acquire)
   ||self.closed.load(Ordering::Acquire)
   ||state.reactor_read_busy{return None;}
  let DirectTcpState{stream:Some(stream),buffer,..}=&mut *state else{return None;};
  if !buffer.is_empty(){
   let count=limit.min(buffer.len()).min(TURN_BYTES);
   let out=buffer.as_slice()[..count].to_vec();
   buffer.consume(count);
   self.sync_flags(&state);
   return Some(out);
  }
  let read_cap=limit.min(65536);
  let try_once=|stream:&mut DirectStream,_buffer:&mut StreamBuf|->Option<Option<Vec<u8>>>{
   loop{
    match read_direct_empty(stream,read_cap){
     Ok(out)=>return Some(Some(out)),
     Err(e) if e.kind()==io::ErrorKind::Interrupted=>continue,
     Err(e) if e.kind()==io::ErrorKind::WouldBlock=>return Some(None),
     Err(_)=>return None,
    }
   }
  };
  match try_once(stream,buffer){
   Some(Some(out))=>Some(out),
   Some(None) if brief_retry_us>0=>{
    let until=Instant::now()+Duration::from_micros(brief_retry_us.min(500));
    let mut spins=0u32;
    loop{
     std::hint::spin_loop();
     spins=spins.wrapping_add(1);
     if spins&3==0
      && (!self.direct_enabled.load(Ordering::Acquire)||self.closed.load(Ordering::Acquire)||Instant::now()>=until){return None;}
     match try_once(stream,buffer){
      Some(Some(out))=>return Some(out),
      Some(None)=>continue,
      None=>return None,
     }
    }
   }
   _=>None,
  }
 }
 /// Attempt a non-blocking raw TCP write on the controller's worker thread,
 /// returning `DirectWrite::Complete`, `Partial`, or `Retry`.
 pub fn try_write_raw_partial(self:&Arc<Self>,actor_id:u64,bytes:&[u8],max_bytes:usize)->DirectWrite{
  let cap=max_bytes.min(MAX_BYTES);
  if actor_id==0||bytes.len()>cap||bytes.len()>TURN_BYTES{return DirectWrite::Retry;}
  if self.owner_actor_id.load(Ordering::Acquire)!=actor_id
   ||!self.direct_enabled.load(Ordering::Acquire)
   ||self.closed.load(Ordering::Acquire){return DirectWrite::Retry;}
  #[cfg(target_os="linux")]
  {
   const WRITE_BLOCKED:u8=FLAG_REACTOR_WRITE_BUSY|FLAG_PARTIAL_WRITE_PENDING|FLAG_WRITE_POISONED;
   if (self.flags.load(Ordering::Acquire)&WRITE_BLOCKED)!=0{return DirectWrite::Retry;}
   if bytes.is_empty(){return DirectWrite::Complete(0);}
   let Some(fd)=self.acquire_io_ref() else{return DirectWrite::Retry;};
   if self.owner_actor_id.load(Ordering::Acquire)!=actor_id
    ||!self.direct_enabled.load(Ordering::Acquire)
    ||self.closed.load(Ordering::Acquire)
    ||(self.flags.load(Ordering::Acquire)&WRITE_BLOCKED)!=0
   {
    self.release_io_ref();
    return DirectWrite::Retry;
   }
   let mut written=0usize;
   for _ in 0..8{
    if written==bytes.len(){break;}
    let n=unsafe{libc::send(fd,bytes[written..].as_ptr() as *const libc::c_void,bytes.len()-written,libc::MSG_DONTWAIT|libc::MSG_NOSIGNAL)};
    if n>0{written+=n as usize;}
    else if n==0{break;}
    else{
     let err=io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO);
     if err==libc::EINTR{continue;}
     break;
    }
   }
   self.release_io_ref();
   if written==bytes.len(){
    DirectWrite::Complete(bytes.len() as u64)
   }else if written==0{
    DirectWrite::Retry
   }else{
    let mut state=lock_direct(&self.inner);
    state.partial_write_pending=true;
    self.sync_flags(&state);
    DirectWrite::Partial(PartialWrite{
     direct:Arc::clone(self),
     bytes:bytes[written..].to_vec(),
     offset:0,
     reported:bytes.len(),
     handed_off:false,
    })
   }
  }
  #[cfg(not(target_os="linux"))]
  {
   let Ok(mut state)=self.inner.try_lock() else{return DirectWrite::Retry;};
   if self.owner_actor_id.load(Ordering::Acquire)!=actor_id
    ||!self.direct_enabled.load(Ordering::Acquire)
    ||self.closed.load(Ordering::Acquire)
    ||state.reactor_write_busy
    ||state.partial_write_pending
    ||state.write_poisoned{return DirectWrite::Retry;}
   let DirectTcpState{stream:Some(stream),partial_write_pending,..}=&mut *state else{return DirectWrite::Retry;};
   if bytes.is_empty(){return DirectWrite::Complete(0);}
   let mut written=0usize;
   for _ in 0..8{
    if written==bytes.len(){return DirectWrite::Complete(bytes.len() as u64);}
    match stream.write(&bytes[written..]){
     Ok(0)=>break,
     Ok(n)=>written+=n,
     Err(e) if e.kind()==io::ErrorKind::Interrupted=>continue,
     Err(_)=>break,
    }
   }
   if written==bytes.len(){
    DirectWrite::Complete(bytes.len() as u64)
   }else if written==0{
    DirectWrite::Retry
   }else{
    *partial_write_pending=true;
    self.sync_flags(&state);
    DirectWrite::Partial(PartialWrite{
     direct:Arc::clone(self),
     bytes:bytes[written..].to_vec(),
     offset:0,
     reported:bytes.len(),
     handed_off:false,
    })
   }
  }
 }
  /// Attempt a zero-copy non-blocking Packet4 batch read returning a shared
  /// reference to the stream buffer and `(start, len)` payload ranges.
 #[allow(clippy::type_complexity)]
 pub fn try_read_frames_slab(&self,actor_id:u64,limit:usize,max_frames:usize,brief_retry_us:u64)->Option<Option<(Arc<Vec<u8>>,Vec<(u32,u32)>)>>{
  if actor_id==0||limit==0||limit>MAX_BYTES||!(1..=MAX_FRAMES).contains(&max_frames){return None;}
  if self.owner_actor_id.load(Ordering::Acquire)!=actor_id
   ||!self.direct_enabled.load(Ordering::Acquire)
   ||self.closed.load(Ordering::Acquire){return None;}
  let Ok(mut state)=self.inner.try_lock() else{return None;};
  if self.owner_actor_id.load(Ordering::Acquire)!=actor_id
   ||!self.direct_enabled.load(Ordering::Acquire)
   ||self.closed.load(Ordering::Acquire)
   ||state.reactor_read_busy{return None;}
  let out={
   let DirectTcpState{stream:Some(stream),buffer,..}=&mut *state else{return None;};
   match read_frames_slab(stream,buffer,limit,max_frames){
   Ok(Some(res))=>Some(res),
   Ok(None) if brief_retry_us>0=>{
    let until=Instant::now()+Duration::from_micros(brief_retry_us.min(500));
    let mut spins=0u32;
    loop{
     std::hint::spin_loop();
     spins=spins.wrapping_add(1);
     if spins&3==0
      && (!self.direct_enabled.load(Ordering::Acquire)||self.closed.load(Ordering::Acquire)||Instant::now()>=until){return None;}
     match read_frames_slab(stream,buffer,limit,max_frames){
      Ok(Some(res))=>break Some(res),
      Ok(None)=>continue,
      Err(_)=>break None,
     }
    }
   },
   _=>None,
  }
  };
  self.sync_flags(&state);
  out
 }
 /// Attempt a non-blocking Packet4 batch read on the controller's worker thread.
 /// Returns `Some(frames)` if completed immediately; `None` if it would block,
 /// errored, or is not eligible (caller must fall back to the async Reactor).
 pub fn try_read_frames(&self,actor_id:u64,limit:usize,max_frames:usize,brief_retry_us:u64)->Option<Option<Vec<Vec<u8>>>>{
  if actor_id==0||limit==0||limit>MAX_BYTES||!(1..=MAX_FRAMES).contains(&max_frames){return None;}
  if self.owner_actor_id.load(Ordering::Acquire)!=actor_id
   ||!self.direct_enabled.load(Ordering::Acquire)
   ||self.closed.load(Ordering::Acquire){return None;}
  let Ok(mut state)=self.inner.try_lock() else{return None;};
  if self.owner_actor_id.load(Ordering::Acquire)!=actor_id
   ||!self.direct_enabled.load(Ordering::Acquire)
   ||self.closed.load(Ordering::Acquire)
   ||state.reactor_read_busy{return None;}
  let out={
   let DirectTcpState{stream:Some(stream),buffer,..}=&mut *state else{return None;};
   match read_frames(stream,buffer,limit,max_frames){
   Ok(Progress::Complete(Value::Frames(frames)))=>Some(frames),
   Ok(Progress::Blocked) if brief_retry_us>0=>{
    let until=Instant::now()+Duration::from_micros(brief_retry_us.min(500));
    let mut spins=0u32;
    loop{
     std::hint::spin_loop();
     spins=spins.wrapping_add(1);
     if spins&3==0
      && (!self.direct_enabled.load(Ordering::Acquire)||self.closed.load(Ordering::Acquire)||Instant::now()>=until){return None;}
     match read_frames(stream,buffer,limit,max_frames){
      Ok(Progress::Complete(Value::Frames(frames)))=>break Some(frames),
      Ok(Progress::Blocked)=>continue,
      _=>break None,
     }
    }
   },
   _=>None,
  }
  };
  self.sync_flags(&state);
  out
 }
 /// Attempt a non-blocking Packet4 batch write on the controller's worker thread,
 /// returning an explicit `DirectWrite` that binds any partial write to its caller.
 pub fn try_write_frames_partial(self:&Arc<Self>,actor_id:u64,frames:&[&[u8]],max_bytes:usize)->DirectWrite{
  if actor_id==0||frames.len()>MAX_FRAMES{return DirectWrite::Retry;}
  let cap=max_bytes.min(MAX_BYTES);
  let mut reported=0usize;
  for frame in frames{
   let Some(next)=reported.checked_add(frame.len()) else{return DirectWrite::Retry;};
   reported=next;
   if reported>cap{return DirectWrite::Retry;}
  }
  let wire_len=reported+frames.len()*4;
  if wire_len>TURN_BYTES{return DirectWrite::Retry;}
  if self.owner_actor_id.load(Ordering::Acquire)!=actor_id
   ||!self.direct_enabled.load(Ordering::Acquire)
   ||self.closed.load(Ordering::Acquire){return DirectWrite::Retry;}
  let Ok(mut state)=self.inner.try_lock() else{return DirectWrite::Retry;};
  if self.owner_actor_id.load(Ordering::Acquire)!=actor_id
   ||!self.direct_enabled.load(Ordering::Acquire)
   ||self.closed.load(Ordering::Acquire)
   ||state.reactor_write_busy
   ||state.partial_write_pending
   ||state.write_poisoned{return DirectWrite::Retry;}
  let DirectTcpState{stream:Some(stream),write_buf,partial_write_pending,..}=&mut *state else{return DirectWrite::Retry;};
  write_buf.clear();
  if write_buf.capacity()<wire_len{write_buf.reserve(wire_len);}
  for frame in frames{
   write_buf.extend_from_slice(&(frame.len() as u32).to_be_bytes());
   write_buf.extend_from_slice(frame);
  }
  let mut written=0usize;
  for _ in 0..8{
   if written==wire_len{return DirectWrite::Complete(reported as u64);}
   match stream.write(&write_buf[written..]){
    Ok(0)=>break,
    Ok(n)=>written+=n,
    Err(e) if e.kind()==io::ErrorKind::Interrupted=>continue,
    Err(_)=>break,
   }
  }
  if written==wire_len{
   DirectWrite::Complete(reported as u64)
  }else if written==0{
   DirectWrite::Retry
  }else{
   *partial_write_pending=true;
   let partial=DirectWrite::Partial(PartialWrite{
    direct:Arc::clone(self),
    bytes:write_buf[written..].to_vec(),
    offset:0,
    reported,
    handed_off:false,
   });
   self.sync_flags(&state);
   partial
  }
 }
 /// Convenience non-blocking Packet4 batch write for direct callers that do not
 /// hand off partial writes. Any partial write poisons and closes the socket.
 pub fn try_write_frames(self:&Arc<Self>,actor_id:u64,frames:&[&[u8]])->Option<u64>{
  match self.try_write_frames_partial(actor_id,frames,MAX_BYTES){
   DirectWrite::Complete(n)=>Some(n),
   DirectWrite::Retry=>None,
   DirectWrite::Partial(_partial)=>None,
  }
 }
}
/// Outcome of starting a non-blocking direct TCP connect on `DirectPoller`.
pub enum DirectConnectArm{
 /// Connection established immediately without suspending.
 Connected(Arc<DirectTcp>),
 /// Connection is in progress (`EINPROGRESS`); `EPOLLOUT` is armed on `DirectPoller`.
 Armed(Arc<DirectTcp>),
 /// Non-blocking connect failed synchronously.
 Err(io::Error),
}
/// Outcome of resuming an armed direct TCP connect after `EPOLLOUT` wakeup.
pub enum DirectConnectResume{
 /// Connection established and `EPOLLOUT` disarmed; socket is ready for direct I/O.
 Connected,
 /// Still in progress (spurious wakeup); re-armed on `DirectPoller`.
 Armed,
 /// Connect failed; socket has been closed.
 Err(io::Error),
}
impl DirectTcp{
 /// Construct a connected direct-only TCP stream already registered on `DirectPoller`
 /// without going through a `Reactor` thread.
 pub fn from_accepted_direct(stream:DirectAcceptedStream,handle:u64,owner_actor_id:u64,slot:SocketSlot,poller:Arc<DirectPoller>)->Arc<Self>{
  let mut stream=stream.0;
  let _=stream.set_nodelay(true);
  poller.register(stream.tcp(),handle);
  let direct=Self::new_stream(stream,true,DirectClosedQueue::new(),Some(poller));
  direct.handle.store(handle,Ordering::Release);
  direct.owner_actor_id.store(owner_actor_id,Ordering::Release);
  lock_direct(&direct.inner).slot_guard=Some(slot);
  direct
 }
 /// Synchronously close the underlying OS socket, deregister from `DirectPoller`,
 /// release any direct-only `SocketSlot`, and wake armed readers/writers.
 /// Idempotent: returns `true` on the first close, `false` if already closed.
 pub fn close_now(&self)->bool{
  if self.closed.swap(true,Ordering::AcqRel){return false;}
  let handle=self.handle.load(Ordering::Acquire);
  self.direct_enabled.store(false,Ordering::Release);
  self.epollout_armed.store(false,Ordering::Release);
  self.close_io_refs();
  self.cancel_wheel_deadline(handle);
  {
   let mut state=lock_direct(&self.inner);
   state.reactor_read_busy=false;
   state.reactor_write_busy=false;
   state.partial_write_pending=false;
   self.sync_flags(&state);
   if let Some(mut stream)=state.stream.take(){
    if let Some(poller)=&self.poller{poller.deregister(stream.tcp(),handle);}
    let _=stream.shutdown(std::net::Shutdown::Both);
    drop(stream);
   }
   state.slot_guard=None;
  }
  let _=self.wake_direct_reader(false,false);
  let _=self.wake_direct_writer(false,false);
  true
 }
 /// Symmetric 4-tuple port hash so loopback / same-host client and server endpoints
 /// land on the same `DirectPoller` shard while remote connections distribute uniformly.
 #[inline]
 pub fn symmetric_port_hash(a:u16,b:u16)->usize{
  let x=(a^b) as usize;
  x^(x>>4)^(x>>8)
 }
 /// Start a non-blocking TCP connect directly on `DirectPoller`.
 pub fn start_direct_connect<F>(
  addr:SocketAddr,
  handle:u64,
  owner_actor_id:u64,
  slot:SocketSlot,
  poller:Arc<DirectPoller>,
  deadline:Option<Instant>,
  ticket:DirectReadTicket,
  make_hook:F,
 )->DirectConnectArm
 where F:FnOnce()->Arc<dyn DirectReadHook>
 {
  Self::start_direct_connect_sharded(addr,owner_actor_id,slot,poller,deadline,ticket,make_hook,|_|handle)
 }
 /// Start a non-blocking TCP connect directly on `DirectPoller`, allocating
 /// the socket handle after `connect()` assigns the local ephemeral port so both
 /// endpoints of a same-host connection map to the same poller shard.
 pub fn start_direct_connect_sharded<F,A>(
  addr:SocketAddr,
  owner_actor_id:u64,
  slot:SocketSlot,
  poller:Arc<DirectPoller>,
  deadline:Option<Instant>,
  ticket:DirectReadTicket,
  make_hook:F,
  alloc_handle:A,
 )->DirectConnectArm
 where F:FnOnce()->Arc<dyn DirectReadHook>, A:FnOnce(Option<usize>)->u64
 {
  let mut stream=match TcpStream::connect(addr){
   Ok(s)=>s,
   Err(e)=>return DirectConnectArm::Err(e),
  };
  let hint=stream.local_addr().ok().map(|l|Self::symmetric_port_hash(l.port(),addr.port()));
  let handle=alloc_handle(hint);
  match connect_progress(&mut stream){
   Ok(Progress::Complete(_))=>{
    poller.register(&mut stream,handle);
    let direct=Self::new(stream,true,DirectClosedQueue::new(),Some(poller));
    direct.handle.store(handle,Ordering::Release);
    direct.owner_actor_id.store(owner_actor_id,Ordering::Release);
    lock_direct(&direct.inner).slot_guard=Some(slot);
    return DirectConnectArm::Connected(direct);
   }
   Err(e)=>return DirectConnectArm::Err(e),
   Ok(Progress::Blocked|Progress::More)=>{}
  }
  let direct=Self::new(stream,false,DirectClosedQueue::new(),Some(Arc::clone(&poller)));
  direct.handle.store(handle,Ordering::Release);
  direct.owner_actor_id.store(owner_actor_id,Ordering::Release);
  lock_direct(&direct.inner).slot_guard=Some(slot);
  direct.ensure_hook(owner_actor_id,make_hook);
  direct.write_invocation.store(ticket.invocation,Ordering::Relaxed);
  direct.write_ordinal.store(ticket.ordinal,Ordering::Relaxed);
  let dl_ns=deadline.map_or(0,instant_to_rel_ns);
  direct.write_deadline_ns.store(dl_ns,Ordering::Relaxed);
  direct.epollout_armed.store(true,Ordering::Release);
  direct.write_armed_state.store(READ_ARMED,Ordering::SeqCst);
  poller.inc_armed(handle);
  {
   let mut state=lock_direct(&direct.inner);
   if let Some(s)=state.stream.as_mut(){poller.register_with_write(s.tcp(),handle);}
  }
  if let Some(dl)=deadline{direct.ensure_wheel_deadline(handle,dl,dl_ns);}
  // SeqCst Dekker double-check: connection may have completed before poller register.
  std::sync::atomic::fence(Ordering::SeqCst);
  let recheck={
   let mut state=lock_direct(&direct.inner);
   match state.stream.as_mut(){
    Some(s)=>connect_progress_stream(s),
    None=>Err(closed()),
   }
  };
  match recheck{
   Ok(Progress::Complete(_))=>{
    direct.cancel_direct_writer();
    direct.cancel_wheel_deadline(handle);
    direct.direct_enabled.store(true,Ordering::Release);
    DirectConnectArm::Connected(direct)
   }
   Err(e)=>{
    direct.close_now();
    DirectConnectArm::Err(e)
   }
   Ok(Progress::Blocked|Progress::More)=>DirectConnectArm::Armed(direct),
  }
 }
 /// Start a non-blocking TLS connect with ALPN, custom CA or `verify_none`, and symmetric shard placement.
 #[allow(clippy::too_many_arguments)]
 pub fn start_direct_connect_tls_sharded<F,A>(
  addr:SocketAddr,
  server_name:&str,
  ca:Option<&str>,
  verify_none:bool,
  alpn_csv:&str,
  owner_actor_id:u64,
  slot:SocketSlot,
  poller:Arc<DirectPoller>,
  deadline:Option<Instant>,
  ticket:DirectReadTicket,
  make_hook:F,
  alloc_handle:A,
 )->DirectConnectArm
 where F:FnOnce()->Arc<dyn DirectReadHook>, A:FnOnce(Option<usize>)->u64
 {
  let alpn=cel_tls::parse_alpn_csv(alpn_csv);
  let ca_bytes=ca.filter(|s|!s.is_empty()).map(str::as_bytes);
  let config=match cel_tls::client_config_opts(ca_bytes,verify_none,&alpn).map_err(io::Error::other){
   Ok(c)=>c,
   Err(e)=>return DirectConnectArm::Err(e),
  };
  let tcp=match TcpStream::connect(addr){Ok(s)=>s,Err(e)=>return DirectConnectArm::Err(e)};
  let _=tcp.set_nodelay(true);
  let hint=tcp.local_addr().ok().map(|l|Self::symmetric_port_hash(l.port(),addr.port()));
  let handle=alloc_handle(hint);
  let session=match cel_tls::connect(&config,server_name,tcp).map_err(io::Error::other){
   Ok(s)=>s,
   Err(e)=>return DirectConnectArm::Err(e),
  };
  let mut stream=DirectStream::Tls(Box::new(session));
  match connect_progress_stream(&mut stream){
   Ok(Progress::Complete(_))=>{
    poller.register(stream.tcp(),handle);
    let direct=Self::new_stream(stream,true,DirectClosedQueue::new(),Some(poller));
    direct.handle.store(handle,Ordering::Release);
    direct.owner_actor_id.store(owner_actor_id,Ordering::Release);
    lock_direct(&direct.inner).slot_guard=Some(slot);
    return DirectConnectArm::Connected(direct);
   }
   Err(e)=>return DirectConnectArm::Err(e),
   Ok(Progress::Blocked|Progress::More)=>{}
  }
  let wants_read=stream.wants_read();
  let direct=Self::new_stream(stream,false,DirectClosedQueue::new(),Some(Arc::clone(&poller)));
  direct.handle.store(handle,Ordering::Release);
  direct.owner_actor_id.store(owner_actor_id,Ordering::Release);
  lock_direct(&direct.inner).slot_guard=Some(slot);
  direct.ensure_hook(owner_actor_id,make_hook);
  direct.write_invocation.store(ticket.invocation,Ordering::Relaxed);
  direct.write_ordinal.store(ticket.ordinal,Ordering::Relaxed);
  let dl_ns=deadline.map_or(0,instant_to_rel_ns);
  direct.write_deadline_ns.store(dl_ns,Ordering::Relaxed);
  if wants_read{direct.tls_write_wants_read.store(true,Ordering::Release);}
  direct.epollout_armed.store(true,Ordering::Release);
  direct.write_armed_state.store(READ_ARMED,Ordering::SeqCst);
  poller.inc_armed(handle);
  {
   let mut state=lock_direct(&direct.inner);
   if let Some(s)=state.stream.as_mut(){poller.register_with_write(s.tcp(),handle);}
  }
  if let Some(dl)=deadline{direct.ensure_wheel_deadline(handle,dl,dl_ns);}
  std::sync::atomic::fence(Ordering::SeqCst);
  let recheck={
   let mut state=lock_direct(&direct.inner);
   match state.stream.as_mut(){
    Some(s)=>{
     let res=connect_progress_stream(s);
     if matches!(res,Ok(Progress::Blocked|Progress::More))&&s.wants_read(){
      direct.tls_write_wants_read.store(true,Ordering::Release);
     }
     res
    }
    None=>Err(closed()),
   }
  };
  match recheck{
   Ok(Progress::Complete(_))=>{
    direct.cancel_direct_writer();
    direct.cancel_wheel_deadline(handle);
    direct.direct_enabled.store(true,Ordering::Release);
    DirectConnectArm::Connected(direct)
   }
   Err(e)=>{
    direct.close_now();
    DirectConnectArm::Err(e)
   }
   Ok(Progress::Blocked|Progress::More)=>DirectConnectArm::Armed(direct),
  }
 }
 /// Upgrade an already-connected plain TCP `DirectTcp` stream to a client TLS session in-place
 /// (used after HTTP `CONNECT` or SOCKS5 proxy tunnel setup).
 pub fn start_tls_upgrade_client<F>(
  &self,
  owner_actor_id:u64,
  server_name:&str,
  ca:Option<&str>,
  verify_none:bool,
  alpn_csv:&str,
  ticket:DirectReadTicket,
  make_hook:F,
 )->io::Result<Option<String>>
 where F:FnOnce()->Arc<dyn DirectReadHook>
 {
  if self.closed.load(Ordering::Acquire){return Err(closed());}
  if self.owner_actor_id.load(Ordering::Acquire)!=owner_actor_id{
   return Err(invalid("not current socket controller"));
  }
  let alpn=cel_tls::parse_alpn_csv(alpn_csv);
  let ca_bytes=ca.filter(|s|!s.is_empty()).map(str::as_bytes);
  let config=cel_tls::client_config_opts(ca_bytes,verify_none,&alpn).map_err(io::Error::other)?;
  self.cancel_direct_reader();
  self.cancel_direct_writer();
  self.direct_enabled.store(false,Ordering::Release);
  {
   let mut state=lock_direct(&self.inner);
   if !state.buffer.is_empty(){
    let blen=state.buffer.len();
    state.buffer.consume(blen);
    state.stream=None;
    self.closed.store(true,Ordering::Release);
    self.sync_flags(&state);
    return Err(io::Error::new(
     io::ErrorKind::InvalidData,
     "unexpected plaintext bytes buffered before client TLS upgrade",
    ));
   }
   let Some(prev)=state.stream.take() else{return Err(closed());};
   let tcp=match prev{
    DirectStream::Plain(t)=>t,
    other=>{
     state.stream=Some(other);
     return Err(invalid("socket is already TLS"));
    }
   };
   let session=cel_tls::connect(&config,server_name,tcp).map_err(io::Error::other)?;
   state.stream=Some(DirectStream::Tls(Box::new(session)));
   self.sync_flags(&state);
  }
  self.poll_tls_handshake(owner_actor_id,ticket,make_hook)
 }
 /// Drive a server or upgraded-client TLS handshake non-blockingly on `DirectPoller`.
 /// Returns `Ok(Some(alpn))` once the handshake completes, or `Ok(None)` when armed on `DirectPoller`.
 pub fn poll_tls_handshake<F>(
  &self,
  owner_actor_id:u64,
  ticket:DirectReadTicket,
  make_hook:F,
 )->io::Result<Option<String>>
 where F:FnOnce()->Arc<dyn DirectReadHook>
 {
  let handle=self.handle.load(Ordering::Acquire);
  if self.closed.load(Ordering::Acquire){return Err(closed());}
  if self.owner_actor_id.load(Ordering::Acquire)!=owner_actor_id{
   return Err(invalid("not current socket controller"));
  }
  if !self.is_tls(){
   return Ok(Some(String::new()));
  }
  self.cancel_direct_writer();
  self.ensure_hook(owner_actor_id,make_hook);
  let (check,wants_read,wants_write,alpn)={
   let mut state=lock_direct(&self.inner);
   match state.stream.as_mut(){
    Some(s)=>{
     let res=connect_progress_stream(s);
     let proto=if matches!(res,Ok(Progress::Complete(_))){s.alpn_protocol()}else{None};
     (res,s.wants_read(),s.wants_write(),proto)
    }
    None=>(Err(closed()),false,false,None),
   }
  };
  match check{
   Ok(Progress::Complete(_))=>{
    self.cancel_direct_writer();
    self.disarm_epollout(handle);
    self.direct_enabled.store(true,Ordering::Release);
    Ok(Some(alpn.unwrap_or_default()))
   }
   Err(e)=>{
    self.close_now();
    Err(e)
   }
   Ok(Progress::Blocked|Progress::More)=>{
    self.direct_enabled.store(false,Ordering::Release);
    self.write_invocation.store(ticket.invocation,Ordering::Relaxed);
    self.write_ordinal.store(ticket.ordinal,Ordering::Relaxed);
    self.write_deadline_ns.store(0,Ordering::Relaxed);
    if wants_read{self.tls_write_wants_read.store(true,Ordering::Release);}
    if let Some(poller)=&self.poller{poller.inc_armed(handle);}
    self.write_armed_state.store(READ_ARMED,Ordering::SeqCst);
    if wants_write||!wants_read{self.arm_epollout(handle);}
    std::sync::atomic::fence(Ordering::SeqCst);
    let (recheck,alpn2,recheck_wants_write)={
     let mut state=lock_direct(&self.inner);
     match state.stream.as_mut(){
      Some(s)=>{
       let res=connect_progress_stream(s);
       let recheck_wants_write=matches!(res,Ok(Progress::Blocked|Progress::More))&&s.wants_write();
       if matches!(res,Ok(Progress::Blocked|Progress::More)){
        self.tls_write_wants_read.store(s.wants_read(),Ordering::Release);
       }
       let proto=if matches!(res,Ok(Progress::Complete(_))){s.alpn_protocol()}else{None};
       (res,proto,recheck_wants_write)
      }
      None=>(Err(closed()),None,false),
     }
    };
    if recheck_wants_write{self.arm_epollout(handle);}
    match recheck{
     Ok(Progress::Complete(_))=>{
      self.cancel_direct_writer();
      self.disarm_epollout(handle);
      self.direct_enabled.store(true,Ordering::Release);
      Ok(Some(alpn2.unwrap_or_default()))
     }
     Err(e)=>{
      self.close_now();
      Err(e)
     }
     Ok(Progress::Blocked|Progress::More)=>Ok(None),
    }
   }
  }
 }
 /// Start a non-blocking TLS connect directly on `DirectPoller`.
 pub fn start_direct_connect_tls<F>(
  addr:SocketAddr,
  server_name:&str,
  ca:Option<&str>,
  handle:u64,
  owner_actor_id:u64,
  slot:SocketSlot,
  poller:Arc<DirectPoller>,
  deadline:Option<Instant>,
  ticket:DirectReadTicket,
  make_hook:F,
 )->DirectConnectArm
 where F:FnOnce()->Arc<dyn DirectReadHook>
 {
  let config=match ca{
   Some(pem)=>cel_tls::client_config_with_ca(pem.as_bytes()),
   None=>cel_tls::client_config_public(),
  }.map_err(io::Error::other);
  let config=match config{Ok(c)=>c,Err(e)=>return DirectConnectArm::Err(e)};
  let tcp=match TcpStream::connect(addr){Ok(s)=>s,Err(e)=>return DirectConnectArm::Err(e)};
  let session=match cel_tls::connect(&config,server_name,tcp).map_err(io::Error::other){
   Ok(s)=>s,
   Err(e)=>return DirectConnectArm::Err(e),
  };
  let mut stream=DirectStream::Tls(Box::new(session));
  match connect_progress_stream(&mut stream){
   Ok(Progress::Complete(_))=>{
    poller.register(stream.tcp(),handle);
    let direct=Self::new_stream(stream,true,DirectClosedQueue::new(),Some(poller));
    direct.handle.store(handle,Ordering::Release);
    direct.owner_actor_id.store(owner_actor_id,Ordering::Release);
    lock_direct(&direct.inner).slot_guard=Some(slot);
    return DirectConnectArm::Connected(direct);
   }
   Err(e)=>return DirectConnectArm::Err(e),
   Ok(Progress::Blocked|Progress::More)=>{}
  }
  let wants_read=stream.wants_read();
  let direct=Self::new_stream(stream,false,DirectClosedQueue::new(),Some(Arc::clone(&poller)));
  direct.handle.store(handle,Ordering::Release);
  direct.owner_actor_id.store(owner_actor_id,Ordering::Release);
  lock_direct(&direct.inner).slot_guard=Some(slot);
  direct.ensure_hook(owner_actor_id,make_hook);
  direct.write_invocation.store(ticket.invocation,Ordering::Relaxed);
  direct.write_ordinal.store(ticket.ordinal,Ordering::Relaxed);
  let dl_ns=deadline.map_or(0,instant_to_rel_ns);
  direct.write_deadline_ns.store(dl_ns,Ordering::Relaxed);
  if wants_read{direct.tls_write_wants_read.store(true,Ordering::Release);}
  direct.epollout_armed.store(true,Ordering::Release);
  direct.write_armed_state.store(READ_ARMED,Ordering::SeqCst);
  poller.inc_armed(handle);
  {
   let mut state=lock_direct(&direct.inner);
   if let Some(s)=state.stream.as_mut(){poller.register_with_write(s.tcp(),handle);}
  }
  if let Some(dl)=deadline{direct.ensure_wheel_deadline(handle,dl,dl_ns);}
  std::sync::atomic::fence(Ordering::SeqCst);
  let recheck={
   let mut state=lock_direct(&direct.inner);
   match state.stream.as_mut(){
    Some(s)=>{
     let res=connect_progress_stream(s);
     if matches!(res,Ok(Progress::Blocked|Progress::More))&&s.wants_read(){
      direct.tls_write_wants_read.store(true,Ordering::Release);
     }
     res
    }
    None=>Err(closed()),
   }
  };
  match recheck{
   Ok(Progress::Complete(_))=>{
    direct.cancel_direct_writer();
    direct.cancel_wheel_deadline(handle);
    direct.direct_enabled.store(true,Ordering::Release);
    DirectConnectArm::Connected(direct)
   }
   Err(e)=>{
    direct.close_now();
    DirectConnectArm::Err(e)
   }
   Ok(Progress::Blocked|Progress::More)=>DirectConnectArm::Armed(direct),
  }
 }
 /// Resume a pending direct TCP connect after write-readiness wakeup.
 pub fn resume_direct_connect(&self,deadline:Option<Instant>,ticket:DirectReadTicket)->DirectConnectResume{
  let handle=self.handle.load(Ordering::Acquire);
  if self.closed.load(Ordering::Acquire){return DirectConnectResume::Err(closed());}
  self.cancel_wheel_deadline(handle);
  let (check,wants_read,wants_write)={
   let mut state=lock_direct(&self.inner);
   match state.stream.as_mut(){
    Some(s)=>{
     let res=connect_progress_stream(s);
     (res,s.wants_read(),s.wants_write())
    }
    None=>(Err(closed()),false,false),
   }
  };
  match check{
   Ok(Progress::Complete(_))=>{
    self.cancel_direct_writer();
    self.disarm_epollout(handle);
    self.direct_enabled.store(true,Ordering::Release);
    DirectConnectResume::Connected
   }
   Err(e)=>{
    self.close_now();
    DirectConnectResume::Err(e)
   }
   Ok(Progress::Blocked|Progress::More)=>{
    self.write_invocation.store(ticket.invocation,Ordering::Relaxed);
    self.write_ordinal.store(ticket.ordinal,Ordering::Relaxed);
    let dl_ns=deadline.map_or(0,instant_to_rel_ns);
    self.write_deadline_ns.store(dl_ns,Ordering::Relaxed);
    if wants_read{self.tls_write_wants_read.store(true,Ordering::Release);}
    if let Some(poller)=&self.poller{poller.inc_armed(handle);}
    self.write_armed_state.store(READ_ARMED,Ordering::SeqCst);
    if wants_write||!wants_read{self.arm_epollout(handle);}
    if let Some(dl)=deadline{self.ensure_wheel_deadline(handle,dl,dl_ns);}
    std::sync::atomic::fence(Ordering::SeqCst);
    let (recheck,recheck_wants_write)={
     let mut state=lock_direct(&self.inner);
     match state.stream.as_mut(){
      Some(s)=>{
       let res=connect_progress_stream(s);
       let wants_w=matches!(res,Ok(Progress::Blocked|Progress::More))&&s.wants_write();
       if matches!(res,Ok(Progress::Blocked|Progress::More)){
        self.tls_write_wants_read.store(s.wants_read(),Ordering::Release);
       }
       (res,wants_w)
      }
      None=>(Err(closed()),false),
     }
    };
    if recheck_wants_write{self.arm_epollout(handle);}
    match recheck{
     Ok(Progress::Complete(_))=>{
      self.cancel_direct_writer();
      self.cancel_wheel_deadline(handle);
      self.direct_enabled.store(true,Ordering::Release);
      DirectConnectResume::Connected
     }
     Err(e)=>{
      self.close_now();
      DirectConnectResume::Err(e)
     }
     Ok(Progress::Blocked|Progress::More)=>DirectConnectResume::Armed,
    }
   }
  }
 }
 /// Snapshot socket metadata for observer queries on direct-only TCP streams.
 pub fn observer_socket(&self)->Option<SocketInfo>{
  #[cfg(windows)]
  fn descriptor(s:&impl std::os::windows::io::AsRawSocket)->u64{s.as_raw_socket()}
  #[cfg(unix)]
  fn descriptor(s:&impl std::os::fd::AsRawFd)->u64{s.as_raw_fd() as u64}
  let state=lock_direct(&self.inner);
  let stream=state.stream.as_ref()?;
  Some(SocketInfo{
   descriptor:descriptor(stream),
   protocol:if stream.is_tls(){"TLS"}else{"TCP"},
   kind:"stream",
   local:stream.local_addr().ok(),
   peer:stream.peer_addr().ok(),
   reads:usize::from(self.has_direct_reader()),
   writing:self.has_direct_writer(),
   buffered:state.buffer.len(),
   handshake:stream.is_handshaking(),
  })
 }
}
/// Outcome of attempting a lock-free non-blocking direct TCP accept or arming `DirectPoller`.
/// An accepted non-blocking TCP stream ready for `DirectTcp::from_accepted_direct`.
pub struct DirectAcceptedStream(DirectStream);
impl DirectAcceptedStream{
 /// Symmetric shard hint derived from `(local_port, peer_port)` so same-host
 /// accepted streams land on the same `DirectPoller` shard as their client peer.
 pub fn symmetric_shard_hint(&self)->Option<usize>{
  let local=self.0.local_addr().ok()?;
  let peer=self.0.peer_addr().ok()?;
  Some(DirectTcp::symmetric_port_hash(local.port(),peer.port()))
 }
}
pub enum DirectAcceptArm{
 /// Accepted a new TCP stream and reserved its `SocketSlot` immediately.
 Immediate(DirectAcceptedStream,SocketSlot),
 /// Listener queue empty (`EAGAIN`); `DirectPoller` `EPOLLIN` is armed.
 Armed,
 /// Accept failed (e.g., socket capacity reached or OS error).
 Err(io::Error),
 /// Not eligible for direct accept (TLS, closed, concurrent second acceptor, or non-Linux).
 Fallback,
}
/// Lock-free direct TCP listener backed by `DirectPoller` `EPOLLIN` + isolated I/O timing wheel.
pub struct DirectListener{
 handle:AtomicU64,
 direct_enabled:AtomicBool,
 closed:AtomicBool,
 armed_state:AtomicU8,
 io_refs:AtomicU64,
 raw_fd:AtomicI32,
 armed_invocation:AtomicU64,
 armed_ordinal:AtomicU64,
 armed_deadline_ns:AtomicU64,
 wheel_deadline:WheelDeadlineSlot,
 hook_actor_id:AtomicU64,
 hook_binding:ArcSwapOption<DirectHookBinding>,
 slots:SocketSlots,
 poller:Option<Arc<DirectPoller>>,
 tls:Option<Arc<ServerConfig>>,
 inner:Mutex<Option<TcpListener>>,
}
impl Drop for DirectListener{
 fn drop(&mut self){
  let handle=self.handle.load(Ordering::Acquire);
  self.close_io_refs();
  self.cancel_wheel_deadline(handle);
  if self.armed_state.swap(READ_IDLE,Ordering::AcqRel)==READ_ARMED{
   if let Some(poller)=&self.poller{poller.dec_armed(handle);}
  }
  if let Ok(mut guard)=self.inner.lock(){
   if let Some(mut listener)=guard.take(){
    if let Some(poller)=&self.poller{poller.deregister_listener(&mut listener,handle);}
    drop(listener);
   }
  }
 }
}
impl DirectListener{
 pub fn bind_direct(
  addr:SocketAddr,
  handle:u64,
  slots:SocketSlots,
  poller:Arc<DirectPoller>,
 )->io::Result<Arc<Self>>{
  #[cfg(target_os="linux")]
  let mut listener={
   use std::os::fd::FromRawFd;
   let domain=if addr.is_ipv4(){libc::AF_INET}else{libc::AF_INET6};
   let fd=unsafe{libc::socket(domain,libc::SOCK_STREAM|libc::SOCK_NONBLOCK|libc::SOCK_CLOEXEC,0)};
   if fd<0{return Err(io::Error::last_os_error());}
   let one:libc::c_int=1;
   let _=unsafe{libc::setsockopt(fd,libc::SOL_SOCKET,libc::SO_REUSEADDR,(&one as *const libc::c_int).cast(),std::mem::size_of::<libc::c_int>() as libc::socklen_t)};
   let bind_res=match addr{
    SocketAddr::V4(v4)=>{
     let sin=libc::sockaddr_in{
      sin_family:libc::AF_INET as libc::sa_family_t,
      sin_port:v4.port().to_be(),
      sin_addr:libc::in_addr{s_addr:u32::from_ne_bytes(v4.ip().octets())},
      sin_zero:[0;8],
     };
     unsafe{libc::bind(fd,(&sin as *const libc::sockaddr_in).cast(),std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t)}
    }
    SocketAddr::V6(v6)=>{
     let sin6=libc::sockaddr_in6{
      sin6_family:libc::AF_INET6 as libc::sa_family_t,
      sin6_port:v6.port().to_be(),
      sin6_flowinfo:v6.flowinfo(),
      sin6_addr:libc::in6_addr{s6_addr:v6.ip().octets()},
      sin6_scope_id:v6.scope_id(),
     };
     unsafe{libc::bind(fd,(&sin6 as *const libc::sockaddr_in6).cast(),std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t)}
    }
   };
   if bind_res<0{
    let e=io::Error::last_os_error();
    unsafe{libc::close(fd);}
    return Err(e);
   }
   if unsafe{libc::listen(fd,4096)}<0{
    let e=io::Error::last_os_error();
    unsafe{libc::close(fd);}
    return Err(e);
   }
   let std_listener=unsafe{std::net::TcpListener::from_raw_fd(fd)};
   TcpListener::from_std(std_listener)
  };
  #[cfg(not(target_os="linux"))]
  let mut listener=TcpListener::bind(addr)?;
  poller.register_listener(&mut listener,handle);
  let out=Self::new(listener,true,slots,Some(poller));
  out.handle.store(handle,Ordering::Release);
  Ok(out)
 }
 pub fn bind_direct_tls(
  addr:SocketAddr,
  cert_pem:&str,
  key_pem:&str,
  alpn_csv:&str,
  handle:u64,
  slots:SocketSlots,
  poller:Arc<DirectPoller>,
 )->io::Result<Arc<Self>>{
  let alpn=cel_tls::parse_alpn_csv(alpn_csv);
  let tls_cfg=cel_tls::server_config_alpn(cert_pem.as_bytes(),key_pem.as_bytes(),&alpn).map_err(io::Error::other)?;
  #[cfg(target_os="linux")]
  let mut listener={
   use std::os::fd::FromRawFd;
   let domain=if addr.is_ipv4(){libc::AF_INET}else{libc::AF_INET6};
   let fd=unsafe{libc::socket(domain,libc::SOCK_STREAM|libc::SOCK_NONBLOCK|libc::SOCK_CLOEXEC,0)};
   if fd<0{return Err(io::Error::last_os_error());}
   let one:libc::c_int=1;
   let _=unsafe{libc::setsockopt(fd,libc::SOL_SOCKET,libc::SO_REUSEADDR,(&one as *const libc::c_int).cast(),std::mem::size_of::<libc::c_int>() as libc::socklen_t)};
   let bind_res=match addr{
    SocketAddr::V4(v4)=>{
     let sin=libc::sockaddr_in{
      sin_family:libc::AF_INET as libc::sa_family_t,
      sin_port:v4.port().to_be(),
      sin_addr:libc::in_addr{s_addr:u32::from_ne_bytes(v4.ip().octets())},
      sin_zero:[0;8],
     };
     unsafe{libc::bind(fd,(&sin as *const libc::sockaddr_in).cast(),std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t)}
    }
    SocketAddr::V6(v6)=>{
     let sin6=libc::sockaddr_in6{
      sin6_family:libc::AF_INET6 as libc::sa_family_t,
      sin6_port:v6.port().to_be(),
      sin6_flowinfo:v6.flowinfo(),
      sin6_addr:libc::in6_addr{s6_addr:v6.ip().octets()},
      sin6_scope_id:v6.scope_id(),
     };
     unsafe{libc::bind(fd,(&sin6 as *const libc::sockaddr_in6).cast(),std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t)}
    }
   };
   if bind_res<0{
    let e=io::Error::last_os_error();
    unsafe{libc::close(fd);}
    return Err(e);
   }
   if unsafe{libc::listen(fd,4096)}<0{
    let e=io::Error::last_os_error();
    unsafe{libc::close(fd);}
    return Err(e);
   }
   let std_listener=unsafe{std::net::TcpListener::from_raw_fd(fd)};
   TcpListener::from_std(std_listener)
  };
  #[cfg(not(target_os="linux"))]
  let mut listener=TcpListener::bind(addr)?;
  poller.register_listener(&mut listener,handle);
  let out=Self::new_tls(listener,Some(tls_cfg),true,slots,Some(poller));
  out.handle.store(handle,Ordering::Release);
  Ok(out)
 }
 /// Immediate non-blocking accept attempt safe for concurrent multi-acceptor callers.
 pub fn try_accept_immediate(&self)->io::Result<Option<(DirectAcceptedStream,SocketSlot)>>{
  if !self.direct_enabled.load(Ordering::Acquire)||self.closed.load(Ordering::Acquire){
   return Err(closed());
  }
  let _=self.armed_state.compare_exchange(READ_READY,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed);
  match self.try_accept_raw()?{
   None=>Ok(None),
   Some(stream)=>{
    let slot=self.slots.acquire()?;
    let accepted=match &self.tls{
     Some(cfg)=>{
      let session=cel_tls::accept(cfg,stream).map_err(io::Error::other)?;
      DirectStream::Tls(Box::new(session))
     }
     None=>DirectStream::Plain(stream),
    };
    Ok(Some((DirectAcceptedStream(accepted),slot)))
   }
  }
 }
 /// Arm a shared multi-acceptor readiness hook on `DirectPoller` if not already armed.
 /// Returns `Ok(Some(...))` if Dekker double-check caught a newly arrived connection.
 pub fn arm_shared_acceptor<F>(&self,hook_id:u64,make_hook:F)->io::Result<Option<(DirectAcceptedStream,SocketSlot)>>
 where F:FnOnce()->Arc<dyn DirectReadHook>
 {
  if !self.direct_enabled.load(Ordering::Acquire)||self.closed.load(Ordering::Acquire)||self.poller.is_none(){
   return Err(closed());
  }
  self.ensure_hook(hook_id,make_hook);
  let handle=self.handle.load(Ordering::Acquire);
  loop{
   match self.armed_state.load(Ordering::Acquire){
    READ_ARMED=>return Ok(None),
    READ_READY=>{
     let _=self.armed_state.compare_exchange(READ_READY,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed);
     if let Some(got)=self.try_accept_immediate()?{
      return Ok(Some(got));
     }
    }
    _=>{
     self.armed_invocation.store(1,Ordering::Relaxed);
     self.armed_ordinal.store(1,Ordering::Relaxed);
     self.armed_deadline_ns.store(0,Ordering::Relaxed);
     if let Some(poller)=&self.poller{poller.inc_armed(handle);}
     match self.armed_state.compare_exchange(READ_IDLE,READ_ARMED,Ordering::SeqCst,Ordering::Acquire){
      Ok(_)=>{
       if !self.direct_enabled.load(Ordering::SeqCst)||self.closed.load(Ordering::SeqCst){
        if self.armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed).is_ok(){
         if let Some(poller)=&self.poller{poller.dec_armed(handle);}
        }
        return Err(closed());
       }
       if let Some(got)=self.try_accept_immediate()?{
        if self.armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed).is_ok(){
         if let Some(poller)=&self.poller{poller.dec_armed(handle);}
        }
        return Ok(Some(got));
       }
       return Ok(None);
      }
      Err(READ_READY)=>{
       if let Some(poller)=&self.poller{poller.dec_armed(handle);}
       continue;
      }
      Err(_)=>{
       if let Some(poller)=&self.poller{poller.dec_armed(handle);}
       return Ok(None);
      }
     }
    }
   }
  }
 }
 pub fn close_now(&self)->bool{
  if self.closed.swap(true,Ordering::AcqRel){return false;}
  let handle=self.handle.load(Ordering::Acquire);
  self.direct_enabled.store(false,Ordering::Release);
  self.close_io_refs();
  self.cancel_wheel_deadline(handle);
  {
   let mut guard=lock_direct(&self.inner);
   if let Some(mut listener)=guard.take(){
    if let Some(poller)=&self.poller{poller.deregister_listener(&mut listener,handle);}
    drop(listener);
   }
  }
  let _=self.wake_direct_acceptor(false,false);
  true
 }
 fn new(listener:TcpListener,direct_enabled:bool,slots:SocketSlots,poller:Option<Arc<DirectPoller>>)->Arc<Self>{
  Self::new_tls(listener,None,direct_enabled,slots,poller)
 }
 fn new_tls(listener:TcpListener,tls:Option<Arc<ServerConfig>>,direct_enabled:bool,slots:SocketSlots,poller:Option<Arc<DirectPoller>>)->Arc<Self>{
  #[cfg(target_os="linux")]
  let raw_fd={
   use std::os::fd::AsRawFd;
   listener.as_raw_fd()
  };
  #[cfg(not(target_os="linux"))]
  let raw_fd:i32=-1;
  Arc::new(Self{
   handle:AtomicU64::new(0),
   direct_enabled:AtomicBool::new(direct_enabled),
   closed:AtomicBool::new(false),
   armed_state:AtomicU8::new(READ_IDLE),
   io_refs:AtomicU64::new(0),
   raw_fd:AtomicI32::new(raw_fd),
   armed_invocation:AtomicU64::new(0),
   armed_ordinal:AtomicU64::new(0),
   armed_deadline_ns:AtomicU64::new(0),
   wheel_deadline:WheelDeadlineSlot::new(),
   hook_actor_id:AtomicU64::new(0),
   hook_binding:ArcSwapOption::empty(),
   slots,
   poller,
   tls,
   inner:Mutex::new(Some(listener)),
  })
 }
 #[inline]
 pub fn handle(&self)->u64{self.handle.load(Ordering::Acquire)}
 pub fn local_addr_direct(&self)->io::Result<SocketAddr>{
  let guard=lock_direct(&self.inner);
  let Some(listener)=guard.as_ref() else{return Err(closed());};
  listener.local_addr()
 }
 #[inline]
 pub fn is_closed(&self)->bool{self.closed.load(Ordering::Acquire)}
 #[inline]
 pub fn has_direct_acceptor(&self)->bool{self.armed_state.load(Ordering::Acquire)==READ_ARMED}
 pub fn set_direct_enabled(&self,enabled:bool){
  self.direct_enabled.store(enabled,Ordering::SeqCst);
  if !enabled{let _=self.wake_direct_acceptor(false,false);}
 }
 #[cfg(target_os="linux")]
 #[inline]
 fn acquire_io_ref(&self)->Option<std::os::fd::RawFd>{
  let prev=self.io_refs.fetch_add(1,Ordering::Acquire);
  if (prev&IO_CLOSED_BIT)!=0{
   self.io_refs.fetch_sub(1,Ordering::Release);
   return None;
  }
  let fd=self.raw_fd.load(Ordering::Acquire);
  if fd<0{
   self.io_refs.fetch_sub(1,Ordering::Release);
   return None;
  }
  Some(fd)
 }
 #[cfg(target_os="linux")]
 #[inline]
 fn release_io_ref(&self){self.io_refs.fetch_sub(1,Ordering::Release);}
 fn close_io_refs(&self){
  self.io_refs.fetch_or(IO_CLOSED_BIT,Ordering::AcqRel);
  self.raw_fd.store(-1,Ordering::Release);
  let mut spins=0u32;
  while (self.io_refs.load(Ordering::Acquire)&!IO_CLOSED_BIT)!=0{
   if spins<64{std::hint::spin_loop();spins+=1;}else{std::thread::yield_now();}
  }
 }
 #[inline]
 fn cancel_wheel_deadline(&self,handle:u64){
  if let Some(poller)=&self.poller{self.wheel_deadline.cancel(poller,handle);}
 }
 #[inline]
 fn ensure_wheel_deadline(&self,handle:u64,dl:Instant,dl_ns:u64){
  let Some(poller)=&self.poller else{return;};
  self.wheel_deadline.ensure(poller,handle,dl,dl_ns,&self.closed);
 }
 #[inline]
 fn ensure_hook<F:FnOnce()->Arc<dyn DirectReadHook>>(&self,actor_id:u64,make_hook:F){
  if self.hook_actor_id.load(Ordering::Acquire)==actor_id{return;}
  self.hook_binding.store(Some(Arc::new(DirectHookBinding{actor_id,hook:make_hook()})));
  self.hook_actor_id.store(actor_id,Ordering::Release);
 }
 /// Clear any cached read/write wakeup hook so a mode switch (e.g. passive <-> active)
 /// installs its new hook instead of reusing a stale binding for the same `actor_id`.
 #[inline]
 pub fn clear_hook(&self){
  self.hook_actor_id.store(0,Ordering::Release);
  self.hook_binding.store(None);
 }
 #[inline]
 fn fire_hook(&self,ticket:DirectReadTicket,timed_out:bool,readable:bool){
  let guard=self.hook_binding.load();
  if let Some(binding)=guard.as_deref(){
   let hook=Arc::clone(&binding.hook);
   drop(guard);
   hook.on_direct_read(ticket,timed_out,readable);
  }
 }
 fn local_addr(&self)->io::Result<SocketAddr>{
  let guard=lock_direct(&self.inner);
  let Some(listener)=guard.as_ref() else{return Err(closed());};
  listener.local_addr()
 }
 fn descriptor(&self)->u64{
  #[cfg(windows)]
  fn desc(s:&impl std::os::windows::io::AsRawSocket)->u64{s.as_raw_socket()}
  #[cfg(unix)]
  fn desc(s:&impl std::os::fd::AsRawFd)->u64{s.as_raw_fd() as u64}
  lock_direct(&self.inner).as_ref().map(desc).unwrap_or(0)
 }
 fn accept_via_reactor(&self)->io::Result<(TcpStream,SocketAddr)>{
  let guard=lock_direct(&self.inner);
  let Some(listener)=guard.as_ref() else{return Err(closed());};
  listener.accept()
 }
 fn close_with_registry(&self,registry:&mio::Registry,mio_registered:bool){
  let handle=self.handle.load(Ordering::Acquire);
  self.closed.store(true,Ordering::Release);
  self.direct_enabled.store(false,Ordering::Release);
  self.close_io_refs();
  self.cancel_wheel_deadline(handle);
  {
   let mut guard=lock_direct(&self.inner);
   if let Some(mut listener)=guard.take(){
    if let Some(poller)=&self.poller{poller.deregister_listener(&mut listener,handle);}
    if mio_registered{let _=registry.deregister(&mut listener);}
    drop(listener);
   }
  }
  let _=self.wake_direct_acceptor(false,false);
 }
 pub fn cancel_direct_acceptor(&self){
  let handle=self.handle.load(Ordering::Acquire);
  self.cancel_wheel_deadline(handle);
  if self.armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed).is_ok(){
   if let Some(poller)=&self.poller{poller.dec_armed(handle);}
  }
 }
 pub fn wake_direct_acceptor(&self,readable:bool,timed_out:bool)->bool{
  let handle=self.handle.load(Ordering::Acquire);
  if !readable{
   if self.armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::SeqCst,Ordering::SeqCst).is_err(){
    return false;
   }
   let ticket=DirectReadTicket{
    invocation:self.armed_invocation.load(Ordering::Acquire),
    ordinal:self.armed_ordinal.load(Ordering::Acquire),
   };
   if let Some(poller)=&self.poller{poller.dec_armed(handle);}
   self.fire_hook(ticket,timed_out,false);
   return true;
  }
  loop{
   match self.armed_state.load(Ordering::Acquire){
    READ_ARMED=>{
     if self.armed_state.compare_exchange_weak(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Acquire).is_ok(){
      let ticket=DirectReadTicket{
       invocation:self.armed_invocation.load(Ordering::Acquire),
       ordinal:self.armed_ordinal.load(Ordering::Acquire),
      };
      if let Some(poller)=&self.poller{poller.dec_armed(handle);}
      self.fire_hook(ticket,timed_out,true);
      return true;
     }
    }
    READ_IDLE=>{
     if self.armed_state.compare_exchange_weak(READ_IDLE,READ_READY,Ordering::AcqRel,Ordering::Relaxed).is_ok(){
      return false;
     }
    }
    _=>return false,
   }
  }
 }
 pub fn expire_direct_accept(&self,now:Instant){
  let handle=self.handle.load(Ordering::Acquire);
  self.wheel_deadline.on_expired(instant_to_rel_ns(now));
  if self.armed_state.load(Ordering::Acquire)!=READ_ARMED{return;}
  let dl_ns=self.armed_deadline_ns.load(Ordering::Acquire);
  if dl_ns==0{return;}
  let now_ns=instant_to_rel_ns(now);
  if now_ns>=dl_ns{
   if self.armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Acquire).is_ok(){
    let ticket=DirectReadTicket{
     invocation:self.armed_invocation.load(Ordering::Acquire),
     ordinal:self.armed_ordinal.load(Ordering::Acquire),
    };
    if let Some(poller)=&self.poller{poller.dec_armed(handle);}
    self.fire_hook(ticket,true,false);
   }
  }else if !self.closed.load(Ordering::Acquire){
   self.ensure_wheel_deadline(handle,rel_ns_to_instant(dl_ns),dl_ns);
  }
 }
 #[cfg(target_os="linux")]
 fn try_accept_raw(&self)->io::Result<Option<TcpStream>>{
  use std::os::fd::FromRawFd;
  let Some(fd)=self.acquire_io_ref() else{return Err(closed());};
  let res=loop{
   let nfd=unsafe{libc::accept4(fd,std::ptr::null_mut(),std::ptr::null_mut(),libc::SOCK_NONBLOCK|libc::SOCK_CLOEXEC)};
   if nfd>=0{
    let std_stream=unsafe{std::net::TcpStream::from_raw_fd(nfd)};
    let _=std_stream.set_nodelay(true);
    break Ok(Some(TcpStream::from_std(std_stream)));
   }
   let err=io::Error::last_os_error();
   match err.raw_os_error(){
    Some(e) if e==libc::EINTR=>continue,
    Some(e) if e==libc::EAGAIN||e==libc::EWOULDBLOCK=>break Ok(None),
    _=>break Err(err),
   }
  };
  self.release_io_ref();
  res
 }
 #[cfg(not(target_os="linux"))]
 fn try_accept_raw(&self)->io::Result<Option<TcpStream>>{
  let guard=lock_direct(&self.inner);
  let Some(listener)=guard.as_ref() else{return Err(closed());};
  loop{
   match listener.accept(){
    Ok((stream,_))=>{
     let _=stream.set_nodelay(true);
     return Ok(Some(stream));
    }
    Err(e) if e.kind()==io::ErrorKind::Interrupted=>continue,
    Err(e) if e.kind()==io::ErrorKind::WouldBlock=>return Ok(None),
    Err(e)=>return Err(e),
   }
  }
 }
 pub fn try_accept_or_arm<F>(&self,actor_id:u64,deadline:Option<Instant>,ticket:DirectReadTicket,make_hook:F)->DirectAcceptArm
 where F:FnOnce()->Arc<dyn DirectReadHook>
 {
  if actor_id==0||!self.direct_enabled.load(Ordering::Acquire)||self.closed.load(Ordering::Acquire)||self.poller.is_none(){
   return DirectAcceptArm::Fallback;
  }
  if self.armed_state.load(Ordering::Acquire)==READ_ARMED{
   return DirectAcceptArm::Fallback;
  }
  let slot=match self.slots.acquire(){
   Ok(s)=>s,
   Err(e)=>return DirectAcceptArm::Err(e),
  };
  let handle=self.handle.load(Ordering::Acquire);
  let mut make_hook=Some(make_hook);
  loop{
   let _=self.armed_state.compare_exchange(READ_READY,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed);
   match self.try_accept_raw(){
    Ok(Some(stream))=>{
      let accepted=match &self.tls{
       Some(cfg)=>match cel_tls::accept(cfg,stream).map_err(io::Error::other){
        Ok(session)=>DirectStream::Tls(Box::new(session)),
        Err(e)=>return DirectAcceptArm::Err(e),
       },
       None=>DirectStream::Plain(stream),
      };
      return DirectAcceptArm::Immediate(DirectAcceptedStream(accepted),slot);
     },
    Ok(None)=>{
     if let Some(mk)=make_hook.take(){self.ensure_hook(actor_id,mk);}
     self.armed_invocation.store(ticket.invocation,Ordering::Relaxed);
     self.armed_ordinal.store(ticket.ordinal,Ordering::Relaxed);
     let dl_ns=deadline.map_or(0,instant_to_rel_ns);
     self.armed_deadline_ns.store(dl_ns,Ordering::Relaxed);
     if let Some(poller)=&self.poller{poller.inc_armed(handle);}
     match self.armed_state.compare_exchange(READ_IDLE,READ_ARMED,Ordering::SeqCst,Ordering::Acquire){
      Ok(_)=>{
       // SeqCst Dekker double-check: catch concurrent set_direct_enabled(false) or close
       // that ran before CAS(READ_ARMED) and therefore saw READ_IDLE in wake_direct_acceptor.
       if !self.direct_enabled.load(Ordering::SeqCst)||self.closed.load(Ordering::SeqCst){
        if self.armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed).is_ok(){
         if let Some(poller)=&self.poller{poller.dec_armed(handle);}
        }
        return DirectAcceptArm::Fallback;
       }
       // SeqCst Dekker double-check: catch a connection queued before CAS(READ_ARMED).
       match self.try_accept_raw(){
        Ok(Some(stream))=>{
         if self.armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed).is_ok(){
          if let Some(poller)=&self.poller{poller.dec_armed(handle);}
         }
         let accepted=match &self.tls{
          Some(cfg)=>match cel_tls::accept(cfg,stream).map_err(io::Error::other){
           Ok(session)=>DirectStream::Tls(Box::new(session)),
           Err(e)=>return DirectAcceptArm::Err(e),
          },
          None=>DirectStream::Plain(stream),
         };
         return DirectAcceptArm::Immediate(DirectAcceptedStream(accepted),slot);
        }
        Ok(None)=>{
         drop(slot);
         if let Some(dl)=deadline{self.ensure_wheel_deadline(handle,dl,dl_ns);}
         return DirectAcceptArm::Armed;
        }
        Err(e)=>{
         if self.armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed).is_ok(){
          if let Some(poller)=&self.poller{poller.dec_armed(handle);}
         }
         return DirectAcceptArm::Err(e);
        }
       }
      }
      Err(READ_READY)=>{
       if let Some(poller)=&self.poller{poller.dec_armed(handle);}
       continue;
      }
      Err(_)=>{
       if let Some(poller)=&self.poller{poller.dec_armed(handle);}
       return DirectAcceptArm::Fallback;
      }
     }
    }
    Err(e)=>return DirectAcceptArm::Err(e),
   }
  }
 }
}
const HANDLE_PAGE_SHIFT:usize=12;
const HANDLE_PAGE_SIZE:usize=1<<HANDLE_PAGE_SHIFT;
const HANDLE_PAGE_MASK:usize=HANDLE_PAGE_SIZE-1;
const HANDLE_PAGE_COUNT:usize=256;
const HANDLE_SLOT_MASK:u64=0xF_FFFF;
const HANDLE_SLOT_EMPTY:u32=DIRECT_SLOT_OVERFLOW as u32;
/// Lock-free per-shard handle allocator shared between the shard's `Reactor` and
/// worker direct-accept / direct-connect paths so handle IDs and local slots never
/// collide under C100K/C1M connection churn.
///
/// Uses a 44-bit version-tagged intrusive freelist over lazily-allocated 4096-slot
/// pages (zero mutexes, zero per-op heap allocation, ABA-safe).
#[repr(align(64))]
pub struct HandleAllocator{
 shard:u16,
 head:AtomicU64,
 next_slot:AtomicU32,
 handle_gen:AtomicU64,
 next_pages:Box<[OnceLock<Box<[AtomicU32]>>]>,
}
static NEXT_HANDLE_EPOCH:AtomicU64=AtomicU64::new(0);
/// 28-bit generation (`bits 32..60`), keeping bits `60..63` strictly `0` so TCP/TLS handles
/// never collide with `H3_REQ_BIT` (`bit 60`), `H3_HANDLE_BIT` (`bit 61`), `TRANSIENT_BIT` (`bit 62`),
/// or `PROTOCOL_BIT` (`bit 63`), while low 32 bits pack `[local_slot:20 | shard:12]`.
const HANDLE_GEN_MASK_28:u64=0x0FFF_FFFF;
#[inline]
fn next_handle_gen_seed()->u64{
 let epoch=NEXT_HANDLE_EPOCH.fetch_add(1,Ordering::Relaxed)&0xFFF;
 ((epoch<<16)|1)&HANDLE_GEN_MASK_28
}
impl HandleAllocator{
 pub fn new(shard:u16)->Arc<Self>{
  let mut pages=Vec::with_capacity(HANDLE_PAGE_COUNT);
  for _ in 0..HANDLE_PAGE_COUNT{pages.push(OnceLock::new());}
  Arc::new(Self{
   shard:shard&(HANDLE_SHARD_MASK as u16),
   head:AtomicU64::new(u64::from(HANDLE_SLOT_EMPTY)),
   next_slot:AtomicU32::new(0),
   handle_gen:AtomicU64::new(next_handle_gen_seed()),
   next_pages:pages.into_boxed_slice(),
  })
 }
 #[inline]
 fn page_for(&self,slot:usize)->&[AtomicU32]{
  let page_idx=slot>>HANDLE_PAGE_SHIFT;
  self.next_pages[page_idx].get_or_init(||{
   let mut page=Vec::with_capacity(HANDLE_PAGE_SIZE);
   for _ in 0..HANDLE_PAGE_SIZE{page.push(AtomicU32::new(HANDLE_SLOT_EMPTY));}
   page.into_boxed_slice()
  })
 }
 #[inline]
 fn pop_free_slot(&self)->Option<u32>{
  let mut cur=self.head.load(Ordering::Acquire);
  loop{
   let slot=(cur&HANDLE_SLOT_MASK) as u32;
   if slot==HANDLE_SLOT_EMPTY{return None;}
   let page=self.page_for(slot as usize);
   let next=page[(slot as usize)&HANDLE_PAGE_MASK].load(Ordering::Acquire)&HANDLE_SLOT_EMPTY;
   let next_tag=(cur>>20).wrapping_add(1);
   let new_head=(next_tag<<20)|u64::from(next);
   match self.head.compare_exchange_weak(cur,new_head,Ordering::AcqRel,Ordering::Acquire){
    Ok(_)=>return Some(slot),
    Err(observed)=>cur=observed,
   }
  }
 }
 #[inline]
 fn alloc_fresh_slot(&self)->u32{
  let mut cur=self.next_slot.load(Ordering::Relaxed);
  loop{
   if (cur as usize)>=DIRECT_SLOT_OVERFLOW{return HANDLE_SLOT_EMPTY;}
   match self.next_slot.compare_exchange_weak(cur,cur+1,Ordering::Relaxed,Ordering::Relaxed){
    Ok(_)=>return cur,
    Err(observed)=>cur=observed,
   }
  }
 }
 pub fn alloc(&self)->u64{
  let local_slot=self.pop_free_slot().unwrap_or_else(||self.alloc_fresh_slot());
  let gen=loop{
   let g=self.handle_gen.fetch_add(1,Ordering::Relaxed)&HANDLE_GEN_MASK_28;
   if g!=0{break g;}
  };
  (gen<<32)|(u64::from(local_slot)<<HANDLE_SHARD_BITS)|u64::from(self.shard)
 }
 pub fn release(&self,handle:u64){
  let local_slot=handle_local_slot(handle) as u32;
  if (local_slot as usize)<DIRECT_SLOT_OVERFLOW{
   let page=self.page_for(local_slot as usize);
   let cell=&page[(local_slot as usize)&HANDLE_PAGE_MASK];
   let mut cur=self.head.load(Ordering::Acquire);
   loop{
    let cur_slot=(cur&HANDLE_SLOT_MASK) as u32;
    cell.store(cur_slot,Ordering::Relaxed);
    let next_tag=(cur>>20).wrapping_add(1);
    let new_head=(next_tag<<20)|u64::from(local_slot);
    match self.head.compare_exchange_weak(cur,new_head,Ordering::Release,Ordering::Relaxed){
     Ok(_)=>break,
     Err(observed)=>cur=observed,
    }
   }
  }
 }
}
/// Direct non-blocking `recv(MSG_DONTWAIT)` bypassing external reactor readiness caches.
#[cfg(target_os="linux")]
#[inline]
pub fn try_read_raw_fd(fd:std::os::fd::RawFd,buf:&mut [u8])->io::Result<usize>{
 loop{
  let n=unsafe{libc::recv(fd,buf.as_mut_ptr() as *mut libc::c_void,buf.len(),libc::MSG_DONTWAIT)};
  if n>=0{return Ok(n as usize);}
  let err=io::Error::last_os_error();
  if err.kind()==io::ErrorKind::Interrupted{continue;}
  return Err(err);
 }
}
/// Direct non-blocking `recv(MSG_DONTWAIT)` into an uninitialized buffer (zero memset overhead).
#[cfg(target_os="linux")]
#[inline]
pub fn try_read_raw_fd_uninit(fd:std::os::fd::RawFd,buf:&mut [std::mem::MaybeUninit<u8>])->io::Result<usize>{
 loop{
  let n=unsafe{libc::recv(fd,buf.as_mut_ptr() as *mut libc::c_void,buf.len(),libc::MSG_DONTWAIT)};
  if n>=0{return Ok(n as usize);}
  let err=io::Error::last_os_error();
  if err.kind()==io::ErrorKind::Interrupted{continue;}
  return Err(err);
 }
}
/// Direct non-blocking `send(MSG_DONTWAIT | MSG_NOSIGNAL)` bypassing external reactor readiness caches.
#[cfg(target_os="linux")]
#[inline]
pub fn try_write_raw_fd(fd:std::os::fd::RawFd,buf:&[u8])->io::Result<usize>{
 loop{
  let n=unsafe{libc::send(fd,buf.as_ptr() as *const libc::c_void,buf.len(),libc::MSG_DONTWAIT|libc::MSG_NOSIGNAL)};
  if n>=0{return Ok(n as usize);}
  let err=io::Error::last_os_error();
  if err.kind()==io::ErrorKind::Interrupted{continue;}
  return Err(err);
 }
}
/// Result of a single non-blocking poll attempt inside `DirectFdWaiter::try_arm_with`.
#[cfg(target_os="linux")]
pub enum DirectFdTry<R>{
 Ready(R),
 WouldBlock,
 Fallback,
}
/// Outcome of an inline lock-free poll-or-arm attempt on `DirectFdWaiter`.
#[cfg(target_os="linux")]
pub enum DirectFdArm<R>{
 Immediate(R),
 Armed,
 Fallback,
}
/// Lock-free `EPOLLIN | EPOLLRDHUP | EPOLLET` readiness waiter registered on
/// `DirectPoller` for an external non-blocking socket fd (e.g. WebSocket).
/// Caller MUST call `close_now()` (or drop this waiter) before closing the fd.
#[cfg(target_os="linux")]
pub struct DirectFdWaiter{
 fd:std::os::fd::RawFd,
 handle:u64,
 closed:AtomicBool,
 armed_state:AtomicU8,
 armed_invocation:AtomicU64,
 armed_ordinal:AtomicU64,
 armed_deadline_ns:AtomicU64,
 wheel_deadline:WheelDeadlineSlot,
 hook_actor_id:AtomicU64,
 hook_binding:ArcSwapOption<DirectHookBinding>,
 poller:Arc<DirectPoller>,
}
#[cfg(target_os="linux")]
impl Drop for DirectFdWaiter{
 fn drop(&mut self){
  self.close_now();
  if self.armed_state.swap(READ_IDLE,Ordering::AcqRel)==READ_ARMED{
   self.poller.dec_armed(self.handle);
  }
 }
}
#[cfg(target_os="linux")]
impl DirectFdWaiter{
 pub fn new(fd:std::os::fd::RawFd,handle:u64,poller:Arc<DirectPoller>)->Arc<Self>{
  poller.register_fd(fd,handle,false);
  Arc::new(Self{
   fd,
   handle,
   closed:AtomicBool::new(false),
   armed_state:AtomicU8::new(READ_IDLE),
   armed_invocation:AtomicU64::new(0),
   armed_ordinal:AtomicU64::new(0),
   armed_deadline_ns:AtomicU64::new(0),
   wheel_deadline:WheelDeadlineSlot::new(),
   hook_actor_id:AtomicU64::new(0),
   hook_binding:ArcSwapOption::empty(),
   poller,
  })
 }
 #[inline]
 pub fn is_closed(&self)->bool{self.closed.load(Ordering::Acquire)}
 #[inline]
 fn cancel_wheel_deadline(&self){
  self.wheel_deadline.cancel(&self.poller,self.handle);
 }
 #[inline]
 fn ensure_wheel_deadline(&self,dl:Instant,dl_ns:u64){
  self.wheel_deadline.ensure(&self.poller,self.handle,dl,dl_ns,&self.closed);
 }
 #[inline]
 fn ensure_hook<F:FnOnce()->Arc<dyn DirectReadHook>>(&self,actor_id:u64,make_hook:F){
  if self.hook_actor_id.load(Ordering::Acquire)==actor_id{return;}
  self.hook_binding.store(Some(Arc::new(DirectHookBinding{actor_id,hook:make_hook()})));
  self.hook_actor_id.store(actor_id,Ordering::Release);
 }
 /// Clear any cached read/write wakeup hook so a mode switch (e.g. passive <-> active)
 /// installs its new hook instead of reusing a stale binding for the same `actor_id`.
 #[inline]
 pub fn clear_hook(&self){
  self.hook_actor_id.store(0,Ordering::Release);
  self.hook_binding.store(None);
 }
 #[inline]
 fn fire_hook(&self,ticket:DirectReadTicket,timed_out:bool,readable:bool){
  let guard=self.hook_binding.load();
  if let Some(binding)=guard.as_deref(){
   let hook=Arc::clone(&binding.hook);
   drop(guard);
   hook.on_direct_read(ticket,timed_out,readable);
  }
 }
 pub fn close_now(&self){
  if self.closed.swap(true,Ordering::AcqRel){return;}
  self.cancel_wheel_deadline();
  self.poller.deregister_fd(self.fd,self.handle);
  let _=self.wake_direct_reader(false,false);
 }
 pub fn cancel_direct_reader(&self){
  self.cancel_wheel_deadline();
  if self.armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed).is_ok(){
   self.poller.dec_armed(self.handle);
  }
 }
 pub fn wake_direct_reader(&self,readable:bool,timed_out:bool)->bool{
  if !readable{
   if self.armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Acquire).is_err(){
    return false;
   }
   let ticket=DirectReadTicket{
    invocation:self.armed_invocation.load(Ordering::Acquire),
    ordinal:self.armed_ordinal.load(Ordering::Acquire),
   };
   self.poller.dec_armed(self.handle);
   self.fire_hook(ticket,timed_out,false);
   return true;
  }
  loop{
   match self.armed_state.load(Ordering::Acquire){
    READ_ARMED=>{
     if self.armed_state.compare_exchange_weak(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Acquire).is_ok(){
      let ticket=DirectReadTicket{
       invocation:self.armed_invocation.load(Ordering::Acquire),
       ordinal:self.armed_ordinal.load(Ordering::Acquire),
      };
      self.poller.dec_armed(self.handle);
      self.fire_hook(ticket,timed_out,true);
      return true;
     }
    }
    READ_IDLE=>{
     if self.armed_state.compare_exchange_weak(READ_IDLE,READ_READY,Ordering::AcqRel,Ordering::Relaxed).is_ok(){
      return false;
     }
    }
    _=>return false,
   }
  }
 }
 pub fn expire_direct_io(&self,now:Instant){
  self.wheel_deadline.on_expired(instant_to_rel_ns(now));
  if self.armed_state.load(Ordering::Acquire)!=READ_ARMED{return;}
  let dl_ns=self.armed_deadline_ns.load(Ordering::Acquire);
  if dl_ns==0{return;}
  let now_ns=instant_to_rel_ns(now);
  if now_ns>=dl_ns{
   if self.armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Acquire).is_ok(){
    let ticket=DirectReadTicket{
     invocation:self.armed_invocation.load(Ordering::Acquire),
     ordinal:self.armed_ordinal.load(Ordering::Acquire),
    };
    self.poller.dec_armed(self.handle);
    self.fire_hook(ticket,true,false);
   }
  }else if !self.closed.load(Ordering::Acquire){
   self.ensure_wheel_deadline(rel_ns_to_instant(dl_ns),dl_ns);
  }
 }
 pub fn try_arm_with<R,T,F,A>(
  &self,
  actor_id:u64,
  ticket:DirectReadTicket,
  make_hook:F,
  on_before_arm:A,
  mut try_op:T,
 )->DirectFdArm<R>
 where T:FnMut()->DirectFdTry<R>,F:FnOnce()->Arc<dyn DirectReadHook>,A:FnOnce()->Option<Instant>
 {
  if actor_id==0||self.closed.load(Ordering::Acquire){
   return DirectFdArm::Fallback;
  }
  if self.armed_state.load(Ordering::Acquire)==READ_ARMED{
   return DirectFdArm::Fallback;
  }
  let mut make_hook=Some(make_hook);
  let mut on_before_arm=Some(on_before_arm);
  let mut armed_deadline:Option<Instant>=None;
  loop{
   if self.armed_state.load(Ordering::Relaxed)==READ_READY{
    let _=self.armed_state.compare_exchange(READ_READY,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed);
   }
   match try_op(){
    DirectFdTry::Ready(res)=>return DirectFdArm::Immediate(res),
    DirectFdTry::Fallback=>return DirectFdArm::Fallback,
    DirectFdTry::WouldBlock=>{}
   }
   if let Some(mk)=make_hook.take(){self.ensure_hook(actor_id,mk);}
   if let Some(arm)=on_before_arm.take(){armed_deadline=arm();}
   self.armed_invocation.store(ticket.invocation,Ordering::Relaxed);
   self.armed_ordinal.store(ticket.ordinal,Ordering::Relaxed);
   let dl_ns=armed_deadline.map_or(0,instant_to_rel_ns);
   self.armed_deadline_ns.store(dl_ns,Ordering::Relaxed);
   self.poller.inc_armed(self.handle);
   match self.armed_state.compare_exchange(READ_IDLE,READ_ARMED,Ordering::SeqCst,Ordering::Acquire){
    Ok(_)=>{
     if self.closed.load(Ordering::Acquire){
      if self.armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed).is_ok(){
       self.poller.dec_armed(self.handle);
      }
      return DirectFdArm::Fallback;
     }
     if let Some(dl)=armed_deadline{self.ensure_wheel_deadline(dl,dl_ns);}
     return DirectFdArm::Armed;
    }
    Err(READ_READY)=>{
     self.poller.dec_armed(self.handle);
     continue;
    }
    Err(_)=>{
     self.poller.dec_armed(self.handle);
     return DirectFdArm::Fallback;
    }
   }
  }
 }
}
/// Outcome of an inline lock-free UDP receive attempt on `DirectUdp`.
pub enum DirectUdpRecvArm<B>{
 Immediate{from:SocketAddr,bytes:B},
 Armed,
 Err(String),
 Fallback,
}
/// Lock-free direct UDP socket backed by `DirectPoller` `EPOLLIN | EPOLLET`
/// and the per-shard I/O timing wheel (zero Tokio spawn, zero `WaitRegistry`).
pub struct DirectUdp{
 handle:u64,
 closed:AtomicBool,
 armed_state:AtomicU8,
 armed_invocation:AtomicU64,
 armed_ordinal:AtomicU64,
 armed_deadline_ns:AtomicU64,
 wheel_deadline:WheelDeadlineSlot,
 hook_actor_id:AtomicU64,
 hook_binding:ArcSwapOption<DirectHookBinding>,
 poller:Arc<DirectPoller>,
 #[cfg(target_os="linux")]
 socket:std::net::UdpSocket,
 #[cfg(not(target_os="linux"))]
 socket:std::sync::RwLock<Option<mio::net::UdpSocket>>,
}
impl Drop for DirectUdp{
 fn drop(&mut self){
  self.close_now();
  if self.armed_state.swap(READ_IDLE,Ordering::AcqRel)==READ_ARMED{
   self.poller.dec_armed(self.handle);
  }
 }
}
impl DirectUdp{
 pub fn new(socket:std::net::UdpSocket,handle:u64,poller:Arc<DirectPoller>)->io::Result<Arc<Self>>{
  socket.set_nonblocking(true)?;
  #[cfg(target_os="linux")]
  {
   use std::os::fd::AsRawFd;
   poller.register_fd(socket.as_raw_fd(),handle,false);
  }
  #[cfg(not(target_os="linux"))]
  let socket={
   let mut mio_sock=mio::net::UdpSocket::from_std(socket);
   poller.register_udp(&mut mio_sock,handle);
   std::sync::RwLock::new(Some(mio_sock))
  };
  Ok(Arc::new(Self{
   handle,
   closed:AtomicBool::new(false),
   armed_state:AtomicU8::new(READ_IDLE),
   armed_invocation:AtomicU64::new(0),
   armed_ordinal:AtomicU64::new(0),
   armed_deadline_ns:AtomicU64::new(0),
   wheel_deadline:WheelDeadlineSlot::new(),
   hook_actor_id:AtomicU64::new(0),
   hook_binding:ArcSwapOption::empty(),
   poller,
   socket,
  }))
 }
 #[inline]
 pub fn handle(&self)->u64{self.handle}
 #[inline]
 pub fn is_closed(&self)->bool{self.closed.load(Ordering::Acquire)}
 #[inline]
 pub fn local_addr(&self)->io::Result<SocketAddr>{
  #[cfg(target_os="linux")]
  {self.socket.local_addr()}
  #[cfg(not(target_os="linux"))]
  {
   let guard=self.socket.read().unwrap_or_else(|e|e.into_inner());
   guard.as_ref().ok_or_else(closed)?.local_addr()
  }
 }
 #[inline]
 pub fn try_clone_socket(&self)->io::Result<std::net::UdpSocket>{
  if self.closed.load(Ordering::Acquire){return Err(closed());}
  #[cfg(target_os="linux")]
  {self.socket.try_clone()}
  #[cfg(not(target_os="linux"))]
  {Err(io::Error::new(io::ErrorKind::Unsupported,"try_clone_socket not supported on non-linux"))}
 }
 #[inline]
 pub fn try_send_to(&self,data:&[u8],target:SocketAddr)->io::Result<usize>{
  if self.closed.load(Ordering::Acquire){return Err(closed());}
  #[cfg(target_os="linux")]
  {self.socket.send_to(data,target)}
  #[cfg(not(target_os="linux"))]
  {
   let guard=self.socket.read().unwrap_or_else(|e|e.into_inner());
   guard.as_ref().ok_or_else(closed)?.send_to(data,target)
  }
 }
 #[inline]
 pub fn try_recv_from_with<R,C:FnOnce(&[u8])->R>(&self,limit:usize,consume:C)->io::Result<Result<(SocketAddr,R),String>>{
  if self.closed.load(Ordering::Acquire){return Err(closed());}
  let cap=limit.min(65535)+1;
  DIRECT_READ_SCRATCH.with(|cell|{
   let mut scratch=cell.borrow_mut();
   #[cfg(target_os="linux")]
   let (size,from)=self.socket.recv_from(&mut scratch[..cap])?;
   #[cfg(not(target_os="linux"))]
   let (size,from)={
    let guard=self.socket.read().unwrap_or_else(|e|e.into_inner());
    guard.as_ref().ok_or_else(closed)?.recv_from(&mut scratch[..cap])?
   };
   if size>limit{
    Ok(Err("datagram exceeds receive limit".into()))
   }else{
    Ok(Ok((from,consume(&scratch[..size]))))
   }
  })
 }
 #[inline]
 fn cancel_wheel_deadline(&self){
  self.wheel_deadline.cancel(&self.poller,self.handle);
 }
 #[inline]
 fn ensure_wheel_deadline(&self,dl:Instant,dl_ns:u64){
  self.wheel_deadline.ensure(&self.poller,self.handle,dl,dl_ns,&self.closed);
 }
 #[inline]
 fn ensure_hook<F:FnOnce()->Arc<dyn DirectReadHook>>(&self,actor_id:u64,make_hook:F){
  if self.hook_actor_id.load(Ordering::Acquire)==actor_id{return;}
  self.hook_binding.store(Some(Arc::new(DirectHookBinding{actor_id,hook:make_hook()})));
  self.hook_actor_id.store(actor_id,Ordering::Release);
 }
 /// Clear any cached read/write wakeup hook so a mode switch (e.g. passive <-> active)
 /// installs its new hook instead of reusing a stale binding for the same `actor_id`.
 #[inline]
 pub fn clear_hook(&self){
  self.hook_actor_id.store(0,Ordering::Release);
  self.hook_binding.store(None);
 }
 #[inline]
 fn fire_hook(&self,ticket:DirectReadTicket,timed_out:bool,readable:bool){
  let guard=self.hook_binding.load();
  if let Some(binding)=guard.as_deref(){
   let hook=Arc::clone(&binding.hook);
   drop(guard);
   hook.on_direct_read(ticket,timed_out,readable);
  }
 }
 pub fn close_now(&self){
  if self.closed.swap(true,Ordering::AcqRel){return;}
  self.cancel_wheel_deadline();
  #[cfg(target_os="linux")]
  {
   use std::os::fd::AsRawFd;
   self.poller.deregister_fd(self.socket.as_raw_fd(),self.handle);
  }
  #[cfg(not(target_os="linux"))]
  {
   let mut guard=self.socket.write().unwrap_or_else(|e|e.into_inner());
   if let Some(mut sock)=guard.take(){
    self.poller.deregister_udp(&mut sock,self.handle);
    drop(sock);
   }
  }
  let _=self.wake_direct_reader(false,false);
 }
 pub fn cancel_direct_reader(&self){
  self.cancel_wheel_deadline();
  if self.armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed).is_ok(){
   self.poller.dec_armed(self.handle);
  }
 }
 pub fn wake_direct_reader(&self,readable:bool,timed_out:bool)->bool{
  if !readable{
   if self.armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Acquire).is_err(){
    return false;
   }
   let ticket=DirectReadTicket{
    invocation:self.armed_invocation.load(Ordering::Acquire),
    ordinal:self.armed_ordinal.load(Ordering::Acquire),
   };
   self.poller.dec_armed(self.handle);
   self.fire_hook(ticket,timed_out,false);
   return true;
  }
  loop{
   match self.armed_state.load(Ordering::Acquire){
    READ_ARMED=>{
     if self.armed_state.compare_exchange_weak(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Acquire).is_ok(){
      let ticket=DirectReadTicket{
       invocation:self.armed_invocation.load(Ordering::Acquire),
       ordinal:self.armed_ordinal.load(Ordering::Acquire),
      };
      self.poller.dec_armed(self.handle);
      self.fire_hook(ticket,timed_out,true);
      return true;
     }
    }
    READ_IDLE=>{
     if self.armed_state.compare_exchange_weak(READ_IDLE,READ_READY,Ordering::AcqRel,Ordering::Relaxed).is_ok(){
      return false;
     }
    }
    _=>return false,
   }
  }
 }
 pub fn expire_direct_io(&self,now:Instant){
  self.wheel_deadline.on_expired(instant_to_rel_ns(now));
  if self.armed_state.load(Ordering::Acquire)!=READ_ARMED{return;}
  let dl_ns=self.armed_deadline_ns.load(Ordering::Acquire);
  if dl_ns==0{return;}
  let now_ns=instant_to_rel_ns(now);
  if now_ns>=dl_ns{
   if self.armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Acquire).is_ok(){
    let ticket=DirectReadTicket{
     invocation:self.armed_invocation.load(Ordering::Acquire),
     ordinal:self.armed_ordinal.load(Ordering::Acquire),
    };
    self.poller.dec_armed(self.handle);
    self.fire_hook(ticket,true,false);
   }
  }else if !self.closed.load(Ordering::Acquire){
   self.ensure_wheel_deadline(rel_ns_to_instant(dl_ns),dl_ns);
  }
 }
 pub fn try_recv_or_arm_with<R,F,A,C>(
  &self,
  actor_id:u64,
  limit:usize,
  ticket:DirectReadTicket,
  make_hook:F,
  on_before_arm:A,
  consume:C,
 )->DirectUdpRecvArm<R>
 where F:FnOnce()->Arc<dyn DirectReadHook>,A:FnOnce()->Option<Instant>,C:FnOnce(&[u8])->R
 {
  if actor_id==0||limit==0||limit>65535||self.closed.load(Ordering::Acquire){
   return DirectUdpRecvArm::Fallback;
  }
  if self.armed_state.load(Ordering::Acquire)==READ_ARMED{
   return DirectUdpRecvArm::Fallback;
  }
  let cap=limit+1;
  let mut make_hook=Some(make_hook);
  let mut on_before_arm=Some(on_before_arm);
  let mut armed_deadline:Option<Instant>=None;
  let mut consume=Some(consume);
  loop{
   if self.armed_state.load(Ordering::Relaxed)==READ_READY{
    let _=self.armed_state.compare_exchange(READ_READY,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed);
   }
   let attempt:io::Result<Result<(SocketAddr,R),String>>=DIRECT_READ_SCRATCH.with(|cell|{
    let mut scratch=cell.borrow_mut();
    #[cfg(target_os="linux")]
    let (size,from)=self.socket.recv_from(&mut scratch[..cap])?;
    #[cfg(not(target_os="linux"))]
    let (size,from)={
     let guard=self.socket.read().unwrap_or_else(|e|e.into_inner());
     guard.as_ref().ok_or_else(closed)?.recv_from(&mut scratch[..cap])?
    };
    if size>limit{
     Ok(Err("datagram exceeds receive limit".into()))
    }else{
     Ok(Ok((from,consume.take().unwrap()(&scratch[..size]))))
    }
   });
   match attempt{
    Ok(Ok((from,bytes)))=>return DirectUdpRecvArm::Immediate{from,bytes},
    Ok(Err(msg))=>return DirectUdpRecvArm::Err(msg),
    Err(e) if e.kind()==io::ErrorKind::Interrupted=>continue,
    Err(e) if e.kind()==io::ErrorKind::WouldBlock=>{
     if let Some(mk)=make_hook.take(){self.ensure_hook(actor_id,mk);}
     if let Some(arm)=on_before_arm.take(){armed_deadline=arm();}
     self.armed_invocation.store(ticket.invocation,Ordering::Relaxed);
     self.armed_ordinal.store(ticket.ordinal,Ordering::Relaxed);
     let dl_ns=armed_deadline.map_or(0,instant_to_rel_ns);
     self.armed_deadline_ns.store(dl_ns,Ordering::Relaxed);
     self.poller.inc_armed(self.handle);
     match self.armed_state.compare_exchange(READ_IDLE,READ_ARMED,Ordering::SeqCst,Ordering::Acquire){
      Ok(_)=>{
       if self.closed.load(Ordering::Acquire){
        if self.armed_state.compare_exchange(READ_ARMED,READ_IDLE,Ordering::AcqRel,Ordering::Relaxed).is_ok(){
         self.poller.dec_armed(self.handle);
        }
        return DirectUdpRecvArm::Fallback;
       }
       if let Some(dl)=armed_deadline{self.ensure_wheel_deadline(dl,dl_ns);}
       return DirectUdpRecvArm::Armed;
      }
      Err(READ_READY)=>{
       self.poller.dec_armed(self.handle);
       continue;
      }
      Err(_)=>{
       self.poller.dec_armed(self.handle);
       return DirectUdpRecvArm::Fallback;
      }
     }
    }
    Err(e)=>return DirectUdpRecvArm::Err(e.to_string()),
   }
  }
 }
}
pub struct SocketInfo {pub descriptor:u64,pub protocol:&'static str,pub kind:&'static str,pub local:Option<SocketAddr>,pub peer:Option<SocketAddr>,pub reads:usize,pub writing:bool,pub buffered:usize,pub handshake:bool}
enum Socket{Listener(Arc<DirectListener>),Stream(Arc<DirectTcp>),Tls(Box<TlsStream<TcpStream>>)}
/// Shared count of live TCP, TLS and application-protocol handles in a VM.
#[derive(Clone)]
pub struct SocketSlots { used:Arc<std::sync::atomic::AtomicUsize>, limit:Option<usize> }
/// Holds one handle slot until its resource is retired.
pub struct SocketSlot(SocketSlots);
impl SocketSlots {
 /// Construct a handle budget shared by the socket reactor and protocol drivers.
 pub fn new(limit:usize)->Self{Self{used:Default::default(),limit:Some(limit)}}
 /// Construct an unbounded handle tracker shared by the socket reactor and protocol drivers.
 pub fn unbounded()->Self{Self{used:Default::default(),limit:None}}
 /// Reserve one slot before publishing a new resource.
 pub fn acquire(&self)->io::Result<SocketSlot>{
  match self.limit {
   Some(limit)=>self.used.try_update(Ordering::AcqRel,Ordering::Relaxed,|n|(n<limit).then(||n+1))
    .map(|_|SocketSlot(self.clone())).map_err(|_|io::Error::new(io::ErrorKind::WouldBlock,"socket capacity reached")),
   None=>{self.used.fetch_add(1,Ordering::AcqRel);Ok(SocketSlot(self.clone()))}
  }
 }
}
impl Drop for SocketSlot{fn drop(&mut self){self.0.used.fetch_sub(1,Ordering::AcqRel);}}
struct Resource{_slot:SocketSlot,token:Token,mio_registered:bool,socket:Socket,tls:Option<Arc<ServerConfig>>,handshake:Option<Instant>,accepts:VecDeque<Pending>,read:Option<Pending>,write:Option<Pending>,write_queue:VecDeque<Pending>,buffer:StreamBuf}
/// Owns persistent TCP/TLS resources, operation deadlines and their Mio poll loop.
///
/// Drive it from one owner thread. Other threads can wake that owner through
/// the [wake handle](Self::waker). Each connection admits one pending read and
/// one pending write. Listeners can queue several accepts.
/// Sentinel local slot index indicating per-shard wait-free table overflow (>1,048,575 live sockets on one shard).
pub const DIRECT_SLOT_OVERFLOW:usize=0xF_FFFF;
pub struct Reactor{poll:Poll,events:Events,waker:Arc<Waker>,slots:SocketSlots,inflight:Option<usize>,max_queued_writes:usize,handshake:Duration,next:usize,handle_shard:Option<u16>,handle_allocator:Option<Arc<HandleAllocator>>,free_slots:Vec<u32>,next_slot:u32,handle_gen:u64,defer_accept:bool,resources:HashMap<u64,Resource>,tokens:HashMap<Token,u64>,ids:HashMap<u64,u64>,active_reads:HashSet<u64>,dirty:VecDeque<u64>,queued:HashSet<u64>,dirty_streak:u8,ready_scratch:Vec<u64>,completed:Vec<Completion>,accepted:Vec<(u64,AcceptedStream)>,
 closed_queue:Arc<DirectClosedQueue>,direct_poller:Option<Arc<DirectPoller>>,pending_drain_ids:HashSet<u64>,handshakes:BTreeSet<(Instant,u64)>,deadlines:BTreeSet<(Instant,u64)>,op_deadlines:HashMap<u64,Instant>,connecting:HashSet<u64>,
 exchanges:Exchanges,exchange_completions:Vec<exchange::Completion>}
impl Reactor{
 /// Create a reactor with the given socket and in-flight capacities.
 pub fn new(capacity:usize,inflight:usize)->io::Result<Self>{
  if capacity==0||inflight==0{return Err(invalid("invalid persistent socket capacities"));}
  let poll=Poll::new()?;let waker=Arc::new(Waker::new(poll.registry(),WAKE)?);
  Ok(Self{poll,events:Events::with_capacity(256),waker,slots:SocketSlots::new(capacity),inflight:Some(inflight),max_queued_writes:DEFAULT_MAX_QUEUED_WRITES,handshake:HANDSHAKE_TIMEOUT,next:2,handle_shard:None,handle_allocator:None,free_slots:Vec::new(),next_slot:0,handle_gen:next_handle_gen_seed(),defer_accept:false,resources:HashMap::new(),tokens:HashMap::new(),ids:HashMap::new(),active_reads:HashSet::new(),dirty:VecDeque::new(),queued:HashSet::new(),dirty_streak:0,ready_scratch:Vec::with_capacity(64),completed:vec![],accepted:vec![],
   closed_queue:DirectClosedQueue::new(),direct_poller:None,pending_drain_ids:HashSet::new(),handshakes:BTreeSet::new(),deadlines:BTreeSet::new(),op_deadlines:HashMap::new(),connecting:HashSet::new(),
   exchanges:Exchanges::new(inflight)?,exchange_completions:vec![]})
 }
 /// Create a reactor without artificial socket or in-flight operation caps.
 pub fn unbounded()->io::Result<Self>{
  let poll=Poll::new()?;let waker=Arc::new(Waker::new(poll.registry(),WAKE)?);
  Ok(Self{poll,events:Events::with_capacity(256),waker,slots:SocketSlots::unbounded(),inflight:None,max_queued_writes:DEFAULT_MAX_QUEUED_WRITES,handshake:HANDSHAKE_TIMEOUT,next:2,handle_shard:None,handle_allocator:None,free_slots:Vec::new(),next_slot:0,handle_gen:next_handle_gen_seed(),defer_accept:false,resources:HashMap::new(),tokens:HashMap::new(),ids:HashMap::new(),active_reads:HashSet::new(),dirty:VecDeque::new(),queued:HashSet::new(),dirty_streak:0,ready_scratch:Vec::with_capacity(64),completed:vec![],accepted:vec![],
   closed_queue:DirectClosedQueue::new(),direct_poller:None,pending_drain_ids:HashSet::new(),handshakes:BTreeSet::new(),deadlines:BTreeSet::new(),op_deadlines:HashMap::new(),connecting:HashSet::new(),
   exchanges:Exchanges::unbounded(),exchange_completions:vec![]})
 }
 /// Configure the per-socket queued write backpressure limit (0 disables queueing).
 pub fn with_max_queued_writes(mut self,limit:usize)->Self{self.max_queued_writes=limit;self}
 /// Share an existing `SocketSlots` tracker across multiple reactor shards.
 pub fn with_shared_slots(mut self,slots:SocketSlots)->Self{self.slots=slots;self}
 /// Encode a 12-bit shard tag (`0..4096`) in the low bits of handles allocated by this reactor.
 pub fn with_handle_shard(mut self,shard:u16)->Self{self.handle_shard=Some(shard&(HANDLE_SHARD_MASK as u16));self}
 /// Share a per-shard `HandleAllocator` with worker direct-accept/direct-connect paths.
 pub fn with_handle_allocator(mut self,shard:u16,allocator:Arc<HandleAllocator>)->Self{self.handle_shard=Some(shard&(HANDLE_SHARD_MASK as u16));self.handle_allocator=Some(allocator);self}
 /// Defer registration of accepted streams so the caller can distribute them across shards.
 pub fn with_deferred_accept(mut self,enabled:bool)->Self{self.defer_accept=enabled;self}
 /// Attach a shared `DirectPoller` for worker-inline non-blocking readiness polling.
 pub fn with_direct_poller(mut self,poller:Arc<DirectPoller>)->Self{self.direct_poller=Some(poller);self}
 /// Drain accepted streams deferred during `poll()` when deferred accept is enabled.
 pub fn take_accepted(&mut self)->Vec<(u64,AcceptedStream)>{let out=std::mem::take(&mut self.accepted);for (id,_) in &out{self.pending_drain_ids.remove(id);}out}
 /// Register a previously accepted stream on this reactor and return its handle.
 pub fn register_accepted(&mut self,accepted:AcceptedStream)->io::Result<u64>{
  match accept_socket(self,accepted.stream,accepted.tls.as_ref())?{
   Value::Handle(handle)=>Ok(handle),
   _=>unreachable!(),
  }
 }
 /// Shortens the handshake window; used by tests that must not wait ten seconds.
 #[cfg(test)]
 pub(crate) fn with_handshake_timeout(mut self,window:Duration)->Self{self.handshake=window;self}
 /// Share the socket capacity with another transport in this VM.
 pub fn slots(&self)->SocketSlots{self.slots.clone()}
 /// Return a handle that can wake a blocked poll from another thread.
 pub fn waker(&self)->WakeHandle{WakeHandle(Arc::clone(&self.waker))}
 /// Admit a one-shot TCP exchange on the same poll as the persistent sockets.
 /// Its ID is scoped to exchanges, and its socket is closed at completion.
 pub fn submit_exchange(&mut self,id:u64,address:SocketAddr,request:Vec<u8>,limit:usize,deadline:Instant)->io::Result<()>{
  if self.inflight.is_some_and(|limit|self.exchanges.active_count()+self.exchange_completions.len()>=limit){
   return Err(io::Error::new(io::ErrorKind::WouldBlock,"TCP exchange capacity reached"));
  }
  if self.exchange_completions.iter().any(|completion|completion.id==id){return Err(invalid("duplicate TCP exchange ID"));}
  self.exchanges.submit(self.poll.registry(),id,address,request,limit,deadline)
 }
 /// Cancel an exchange before its result is taken, discarding any completion.
 pub fn cancel_exchange(&mut self,id:u64)->bool{
  if let Some(index)=self.exchange_completions.iter().position(|completion|completion.id==id){
   self.exchange_completions.remove(index);
   return true;
  }
  self.exchanges.cancel(self.poll.registry(),id)
 }
 /// Take the exchange completions produced by prior calls to [Self::poll].
 pub fn take_exchange_completions(&mut self)->Vec<exchange::Completion>{
  std::mem::take(&mut self.exchange_completions)
 }
 /// Count currently retained listener and connection resources.
 pub fn resources(&self)->usize{self.resources.len()}
 /// Check whether a handle still refers to a resource in this reactor.
 pub fn contains(&self,handle:u64)->bool{self.resources.contains_key(&handle)}
 /// Check for an existing resource with no pending accept, read or write.
 pub fn is_idle(&self,handle:u64)->bool{self.resources.get(&handle).is_some_and(|resource|!matches!(&resource.socket,Socket::Stream(d) if d.has_direct_reader()||d.has_direct_writer())&&!matches!(&resource.socket,Socket::Listener(l) if l.has_direct_acceptor())&&resource.accepts.is_empty()&&resource.read.is_none()&&resource.write.is_none()&&resource.write_queue.is_empty())}
 /// Hint whether the next `poll(timeout)` call may block waiting for OS events.
 pub fn is_poll_blocking_hint(&self)->bool{self.completed.is_empty()&&self.accepted.is_empty()&&self.dirty.is_empty()}
 /// Return the shared direct-I/O handle for an established plain TCP stream.
 pub fn direct_tcp(&self,handle:u64)->Option<Arc<DirectTcp>>{
  match &self.resources.get(&handle)?.socket{
   Socket::Stream(direct)=>Some(Arc::clone(direct)),
   _=>None,
  }
 }
 /// Return the shared direct-I/O handle for a TCP or TLS listener.
 pub fn direct_listener(&self,handle:u64)->Option<Arc<DirectListener>>{
  let r=self.resources.get(&handle)?;
  match &r.socket{
   Socket::Listener(listener)=>Some(Arc::clone(listener)),
   _=>None,
  }
 }
 /// Lazily materialize an existing direct-only `DirectTcp` handle into this reactor
 /// when a fallback operation (such as `TCP_ACTIVE`, framing, or `TRANSFER`) targets it.
 pub fn adopt_direct_stream(&mut self,handle:u64,direct:Arc<DirectTcp>)->io::Result<()>{
  if self.resources.contains_key(&handle){return Ok(());}
  let slot={
   let mut state=lock_direct(&direct.inner);
   if state.stream.is_none(){return Err(closed());}
   match state.slot_guard.take(){
    Some(s)=>s,
    None=>self.slots.acquire()?,
   }
  };
  let token=Token(self.next);
  self.next=self.next.checked_add(2).ok_or_else(||io::Error::other("socket token exhausted"))?;
  direct.materialized.store(true,Ordering::Release);
  self.tokens.insert(token,handle);
  self.resources.insert(handle,Resource{_slot:slot,token,mio_registered:false,socket:Socket::Stream(direct),tls:None,handshake:None,accepts:VecDeque::new(),read:None,write:None,write_queue:VecDeque::new(),buffer:StreamBuf::default()});
  Ok(())
 }
 /// Interrupt only work still waiting on the socket. Already completed
 /// packets keep their completion, and an active write is never truncated.
 pub fn interrupt_for_shutdown(&mut self,id:u64)->bool{
  let Some(handle)=self.ids.get(&id).copied()else{return false;};
  let Some(resource)=self.resources.get(&handle)else{return false;};
  if resource.accepts.iter().any(|pending|pending.id==id)||resource.read.as_ref().is_some_and(|pending|pending.id==id)&&resource.write.is_none()&&resource.write_queue.is_empty(){self.cancel(id)}else{false}
 }
 fn insert(&mut self,mut socket:Socket,tls:Option<Arc<ServerConfig>>)->io::Result<u64>{
  let slot=self.slots.acquire()?;
  let handle=if let Some(allocator)=&self.handle_allocator{
   allocator.alloc()
  }else if let Some(shard)=self.handle_shard{
   let local_slot=self.free_slots.pop().unwrap_or_else(||{
    if (self.next_slot as usize)<DIRECT_SLOT_OVERFLOW{
     let s=self.next_slot;self.next_slot+=1;s
    }else{DIRECT_SLOT_OVERFLOW as u32}
   });
   let gen=self.handle_gen;
   self.handle_gen=self.handle_gen.wrapping_add(1)&HANDLE_GEN_MASK_28;
   if self.handle_gen==0{self.handle_gen=1;}
   (gen<<32)|(u64::from(local_slot)<<HANDLE_SHARD_BITS)|u64::from(shard)
  }else{
   NEXT_HANDLE.try_update(Ordering::Relaxed,Ordering::Relaxed,|id|id.checked_add(1)).map_err(|_|io::Error::other("socket handle exhausted"))?
  };
  let token=Token(self.next);self.next=self.next.checked_add(2).ok_or_else(||io::Error::other("socket token exhausted"))?;
  let mut mio_registered=true;
  match &mut socket{
   Socket::Listener(listener)=>{
    listener.handle.store(handle,Ordering::Release);
    let mut guard=lock_direct(&listener.inner);
    let Some(socket)=guard.as_mut() else{return Err(closed());};
    let use_direct=listener.poller.is_some()&&listener.direct_enabled.load(Ordering::Acquire);
    if use_direct{
     if let Some(poller)=&listener.poller{
      poller.register_listener(socket,handle);
     }
     mio_registered=false;
    }else{
     self.poll.registry().register(socket,token,Interest::READABLE)?;
    }
   },
   Socket::Stream(direct)=>{
    direct.handle.store(handle,Ordering::Release);
    direct.materialized.store(true,Ordering::Release);
    let mut state=lock_direct(&direct.inner);
    let Some(stream)=state.stream.as_mut() else{return Err(closed());};
    let _=stream.set_nodelay(true);
    if direct.poller.is_some()&&direct.direct_enabled.load(Ordering::Acquire){
     if let Some(poller)=&direct.poller{poller.register(stream.tcp(),handle);}
     mio_registered=false;
    }else{
     self.poll.registry().register(stream.tcp(),token,Interest::READABLE.add(Interest::WRITABLE))?;
     #[cfg(target_os="linux")]
     if let Some(poller)=&direct.poller{poller.register(stream.tcp(),handle);}
    }
   },
   Socket::Tls(session)=>{let _=session.tcp().set_nodelay(true);self.poll.registry().register(session.tcp(),token,Interest::READABLE.add(Interest::WRITABLE))?;},
  }
  let handshake=matches!(socket,Socket::Tls(_)).then(||Instant::now()+self.handshake);
  if let Some(at)=handshake{self.handshakes.insert((at,handle));}
  self.tokens.insert(token,handle);self.resources.insert(handle,Resource{_slot:slot,token,mio_registered,socket,tls,handshake,accepts:VecDeque::new(),read:None,write:None,write_queue:VecDeque::new(),buffer:StreamBuf::default()});Ok(handle)
 }
 fn track_deadline(&mut self,id:u64,deadline:Option<Instant>){if let Some(at)=deadline{self.op_deadlines.insert(id,at);self.deadlines.insert((at,id));}}
 fn untrack_deadline(&mut self,id:u64){if let Some(at)=self.op_deadlines.remove(&id){self.deadlines.remove(&(at,id));}}
 fn done(&mut self,id:u64,result:io::Result<Value>){self.untrack_deadline(id);self.active_reads.remove(&id);self.ids.remove(&id);self.pending_drain_ids.insert(id);self.completed.push(Completion{id,result});}
 fn queue(&mut self,handle:u64){if self.resources.contains_key(&handle)&&self.queued.insert(handle){self.dirty.push_back(handle);}}
 /// Read one live socket on its owning I/O thread.
 pub fn observer_socket(&self,id:u64)->Option<SocketInfo>{
  let r=self.resources.get(&id)?;
  let (protocol,kind)=match &r.socket{Socket::Listener(_) =>(if r.tls.is_some(){"TLS"}else{"TCP"},"listener"),Socket::Stream(d)=>(if (d.flags.load(Ordering::Acquire)&FLAG_IS_TLS)!=0{"TLS"}else{"TCP"},"stream"),Socket::Tls(_)=>("TLS","stream")};
  #[cfg(windows)]
  fn descriptor(s:&impl std::os::windows::io::AsRawSocket)->u64{s.as_raw_socket()}
  #[cfg(unix)]
  fn descriptor(s:&impl std::os::fd::AsRawFd)->u64{s.as_raw_fd() as u64}
  let (descriptor,buffered)=match &r.socket{
   Socket::Listener(l)=>(l.descriptor(),r.buffer.len()),
   Socket::Stream(d)=>{let state=lock_direct(&d.inner);(state.stream.as_ref().map(descriptor).unwrap_or(0),state.buffer.len())},
   Socket::Tls(s)=>(descriptor(s.transport()),r.buffer.len()),
  };
  Some(SocketInfo{descriptor,protocol,kind,local:self.address(id,false).ok(),peer:self.address(id,true).ok(),reads:r.accepts.len()+usize::from(r.read.is_some()),writing:r.write.is_some()||!r.write_queue.is_empty(),buffered,handshake:r.handshake.is_some()})
 }
 fn address(&self,handle:u64,peer:bool)->io::Result<SocketAddr>{
  match &self.resources.get(&handle).ok_or_else(||invalid("unknown or stale socket handle"))?.socket{
   Socket::Listener(listener)if !peer=>listener.local_addr(),
   Socket::Stream(direct)=>{
    let state=lock_direct(&direct.inner);
    let Some(stream)=state.stream.as_ref() else{return Err(closed());};
    if peer{stream.peer_addr()}else{stream.local_addr()}
   },
   Socket::Tls(session)=>if peer{session.transport().peer_addr()}else{session.transport().local_addr()},
   _=>Err(invalid("listener has no peer address")),
  }
 }
 /// Admit a request with an absolute deadline and an ID unique among pending
 /// and unpublished completed operations. Poll for its eventual result.
 pub fn submit(&mut self,id:u64,request:Request,deadline:Instant)->io::Result<()>{
  self.submit_inner(id,request,Some(deadline))
 }
 /// Only a service's shutdown-aware listener may wait without a deadline.
 /// Capacity, cancellation and TLS handshake deadlines still apply.
 pub fn accept_unbounded(&mut self,id:u64,listener:u64)->io::Result<()>{self.submit_inner(id,Request::Accept(listener),None)}
 fn submit_inner(&mut self,id:u64,request:Request,deadline:Option<Instant>)->io::Result<()>{
  let active=deadline.is_none()&&!matches!(request,Request::Accept(_));
  let at_capacity=self.inflight.is_some_and(|limit|if active{self.active_reads.len()>=limit}else{
   self.ids.len()-self.active_reads.len()+self.completed.len()+self.accepted.len()>=limit
  });
  if self.ids.contains_key(&id)||self.pending_drain_ids.contains(&id)||at_capacity{return Err(io::Error::new(io::ErrorKind::WouldBlock,"socket operation capacity or identity conflict"));}
  if deadline.is_some_and(|at|at<=Instant::now()){return Err(io::Error::new(io::ErrorKind::TimedOut,"socket deadline elapsed"));}
  match request{
   Request::Listen(address)=>{
    let listener=DirectListener::new(TcpListener::bind(address)?,self.direct_poller.is_some(),self.slots.clone(),self.direct_poller.clone());
    let handle=self.insert(Socket::Listener(listener),None)?;self.done(id,Ok(Value::Handle(handle)));
   },
   Request::TlsListen(address,certificate,key)=>{
    let config=cel_tls::server_config(certificate.as_bytes(),key.as_bytes()).map_err(io::Error::other)?;
    let listener=DirectListener::new_tls(TcpListener::bind(address)?,Some(Arc::clone(&config)),self.direct_poller.is_some(),self.slots.clone(),self.direct_poller.clone());
    let handle=self.insert(Socket::Listener(listener),Some(config))?;self.done(id,Ok(Value::Handle(handle)));
   },
   Request::Close(handle)=>{let existed=self.close(handle);self.done(id,Ok(Value::Closed(existed)));},
   Request::NoDelay(handle) | Request::SetNoDelay(handle, _) => {
    let resource=self.resources.get(&handle).ok_or_else(||invalid("unknown or stale socket handle"))?;
    let value=match &resource.socket {
     Socket::Stream(direct)=>{
      let state=lock_direct(&direct.inner);
      let Some(stream)=state.stream.as_ref() else{return Err(closed());};
      if let Request::SetNoDelay(_,enabled)=request { stream.set_nodelay(enabled)?; true }
      else { stream.nodelay()? }
     },
     Socket::Tls(session)=>{
      if let Request::SetNoDelay(_,enabled)=request { session.transport().set_nodelay(enabled)?; true }
      else { session.transport().nodelay()? }
     },
     Socket::Listener(_)=>return Err(invalid("TCP_NODELAY requires a connection")),
    };
    self.done(id,Ok(Value::OptionValue(value)));
   },
   Request::LocalAddr(handle)|Request::PeerAddr(handle)=>{let peer=matches!(request,Request::PeerAddr(_));let address=self.address(handle,peer)?;self.done(id,Ok(Value::Address(address.to_string())));},
   request=>{
    let frame_width=match &request{Request::WriteFrame2(..)=>2,Request::WriteFrame(..)=>4,_=>0};
    let line_write=matches!(&request,Request::WriteLine(..));
    if let Request::ReadUntil(_,_,delimiter)=&request{if delimiter.is_empty()||delimiter.len()>8{return Err(invalid("read delimiter must be 1..8 bytes"));}}
    let(handle,work)=match request{
     Request::TlsConnect(address,server_name,ca)=>{
      let config=match ca.as_deref(){Some(pem)=>cel_tls::client_config_with_ca(pem.as_bytes()),None=>cel_tls::client_config_public()}.map_err(io::Error::other)?;
      let session=cel_tls::connect(&config,&server_name,TcpStream::connect(address)?).map_err(io::Error::other)?;
      (self.insert(Socket::Tls(Box::new(session)),None)?,Work::Connect)
     },
     Request::Connect(address)=>{let handle=self.insert(Socket::Stream(DirectTcp::new(TcpStream::connect(address)?,false,Arc::clone(&self.closed_queue),self.direct_poller.clone())),None)?;(handle,Work::Connect)},
     Request::Accept(handle)=>(handle,Work::Accept),
     Request::ReadFrames(handle,limit,count)=>{
      if limit==0||limit>MAX_BYTES||!(1..=MAX_FRAMES).contains(&count){return Err(invalid("invalid Packet4 read batch limits"));}
      (handle,Work::Read{limit,mode:Mode::Frames(count),bytes:Vec::new()})
     },
     Request::Read(handle,limit)|Request::ReadExact(handle,limit)|Request::ReadFrame(handle,limit)|Request::ReadFrame2(handle,limit)|Request::ReadLine(handle,limit)|Request::ReadUntil(handle,limit,_)=>{
      if limit==0||limit>MAX_BYTES{return Err(invalid("read size exceeds maximum socket byte limit"));}
      let mode=match request{
       Request::ReadExact(..)=>Mode::Exact,
       Request::ReadFrame(..)|Request::ReadFrame2(..)=>Mode::Frame{
        header:[0;4],width:if matches!(request,Request::ReadFrame2(..)){2}else{4},used:0,length:None},
       Request::ReadLine(..)=>Mode::Line,Request::ReadUntil(_,_,delimiter)=>Mode::Until(delimiter),_=>Mode::Raw,
      };
      (handle,Work::Read{limit,mode,bytes:Vec::new()})
     },
     Request::Write(handle,bytes)|Request::WriteFrame(handle,bytes)|Request::WriteFrame2(handle,bytes)|Request::WriteLine(handle,bytes)=>{
      if bytes.len()>MAX_BYTES{return Err(invalid("write exceeds maximum socket byte limit"));}let reported=bytes.len();
      let bytes=if frame_width!=0{
       if frame_width==2&&reported>usize::from(u16::MAX){return Err(invalid("2-byte frame exceeds 65535 bytes"));}
       let header=(reported as u32).to_be_bytes();
       let mut framed=Vec::with_capacity(frame_width+reported);
       framed.extend_from_slice(&header[4-frame_width..]);
       framed.extend(bytes);
       framed
      }
       else if line_write{if bytes.contains(&b'\n'){return Err(invalid("line payload contains LF"));}let mut framed=bytes;framed.push(b'\n');framed}
       else{bytes};
      (handle,Work::Write{bytes,offset:0,reported})
     },
     Request::WriteVectored(handle,chunks)=>{
      let mut total=0usize;
      for c in &chunks{
       total=total.checked_add(c.len()).ok_or_else(||invalid("vectored write overflows"))?;
       if total>MAX_BYTES{return Err(invalid("write exceeds maximum socket byte limit"));}
      }
      (handle,Work::WriteVectored{chunks,chunk_idx:0,offset:0,reported:total})
     },
     Request::WriteFrames(handle,frames)=>{
      if frames.len()>MAX_FRAMES{return Err(invalid("too many Packet4 messages"));}
      let mut reported=0usize;
      for frame in &frames{
       reported=reported.checked_add(frame.len()).ok_or_else(||invalid("Packet4 batch size overflows"))?;
       if reported>MAX_BYTES{return Err(invalid("Packet4 batch exceeds maximum socket byte limit"));}
      }
      let wire_len=reported+frames.len()*4;
      if wire_len<=TURN_BYTES{
       let mut bytes=Vec::with_capacity(wire_len);
       for frame in &frames{
        bytes.extend_from_slice(&(frame.len() as u32).to_be_bytes());
        bytes.extend_from_slice(frame.as_slice());
       }
       (handle,Work::Write{bytes,offset:0,reported})
      }else{
       let mut headers=Vec::with_capacity(frames.len());
       for frame in &frames{headers.push((frame.len() as u32).to_be_bytes());}
       (handle,Work::WriteFrames{frames,headers,part_idx:0,offset:0,reported})
      }
     },
     Request::WritePartial(handle,partial)=>{
      let resource=self.resources.get_mut(&handle).ok_or_else(||invalid("unknown or stale socket handle"))?;
      let Socket::Stream(direct)=&resource.socket else{return Err(invalid("wrong socket kind for partial write"));};
      if resource.write.is_some()||!resource.write_queue.is_empty()||!partial.belongs_to(direct){return Err(invalid("socket write direction already busy or mismatched partial write"));}
      let (bytes,offset,reported)={
       let mut state=lock_direct(&direct.inner);
       if !state.partial_write_pending||state.write_poisoned||state.stream.is_none(){return Err(closed());}
       if !resource.mio_registered{
        if let Some(stream)=state.stream.as_mut(){
         #[cfg(not(target_os="linux"))]
         {
          direct.set_direct_enabled(false);
          if let Some(poller)=&direct.poller{poller.deregister(stream.tcp(),handle);}
         }
         self.poll.registry().register(stream.tcp(),resource.token,Interest::READABLE.add(Interest::WRITABLE))?;
         resource.mio_registered=true;
        }
       }
       let parts=partial.into_parts();
       state.partial_write_pending=false;
       state.reactor_write_busy=true;
       direct.sync_flags(&state);
       parts
      };
      resource.write=Some(Pending{id,deadline,work:Work::Write{bytes,offset,reported}});
      self.ids.insert(id,handle);self.track_deadline(id,deadline);if active{self.active_reads.insert(id);}self.queue(handle);
      return Ok(());
     },_=>unreachable!(),
    };
    let is_connect=matches!(work,Work::Connect);
    let resource=self.resources.get_mut(&handle).ok_or_else(||invalid("unknown or stale socket handle"))?;
    let pending=Pending{id,deadline,work};
    match(&resource.socket,&pending.work){
     (Socket::Listener(listener),Work::Accept)=>{
      if !resource.mio_registered{
       listener.set_direct_enabled(false);
       let mut guard=lock_direct(&listener.inner);
       if let Some(socket)=guard.as_mut(){
        #[cfg(not(target_os="linux"))]
        if let Some(poller)=&listener.poller{poller.deregister_listener(socket,handle);}
        self.poll.registry().register(socket,resource.token,Interest::READABLE)?;
        resource.mio_registered=true;
       }
      }
      resource.accepts.push_back(pending);
     },
     (Socket::Stream(direct),Work::Connect)if resource.write.is_none()&&resource.write_queue.is_empty()=>{
      let mut state=lock_direct(&direct.inner);
      if state.write_poisoned||state.stream.is_none(){return Err(closed());}
      if state.partial_write_pending{return Err(invalid("wrong socket kind or operation direction already busy"));}
      state.reactor_write_busy=true;
      direct.sync_flags(&state);
      drop(state);
      resource.write=Some(pending);
     },
     (Socket::Stream(direct),Work::Write{..}|Work::WriteVectored{..}|Work::WriteFrames{..})if !resource.write.as_ref().is_some_and(|p|matches!(p.work,Work::Connect))=>{
      let mut state=lock_direct(&direct.inner);
      if state.write_poisoned||state.stream.is_none(){return Err(closed());}
      if state.partial_write_pending{return Err(invalid("wrong socket kind or operation direction already busy"));}
      if !resource.mio_registered{
       if let Some(stream)=state.stream.as_mut(){
        #[cfg(not(target_os="linux"))]
        {
         direct.set_direct_enabled(false);
         if let Some(poller)=&direct.poller{poller.deregister(stream.tcp(),handle);}
        }
        self.poll.registry().register(stream.tcp(),resource.token,Interest::READABLE.add(Interest::WRITABLE))?;
        resource.mio_registered=true;
       }
      }
      if resource.write.is_none(){
       state.reactor_write_busy=true;
       direct.sync_flags(&state);
       drop(state);
       resource.write=Some(pending);
      }else if resource.write_queue.len()<self.max_queued_writes{
       state.reactor_write_busy=true;
       direct.sync_flags(&state);
       drop(state);
       resource.write_queue.push_back(pending);
      }else{
       return Err(io::Error::new(io::ErrorKind::WouldBlock,"socket write queue is full"));
      }
     },
     (Socket::Tls(_),Work::Connect)if resource.write.is_none()&&resource.write_queue.is_empty()=>resource.write=Some(pending),
     (Socket::Tls(_),Work::Write{..}|Work::WriteVectored{..}|Work::WriteFrames{..})if !resource.write.as_ref().is_some_and(|p|matches!(p.work,Work::Connect))=>{
      if resource.write.is_none(){
       resource.write=Some(pending);
      }else if resource.write_queue.len()<self.max_queued_writes{
       resource.write_queue.push_back(pending);
      }else{
       return Err(io::Error::new(io::ErrorKind::WouldBlock,"socket write queue is full"));
      }
     },
     (Socket::Stream(direct),Work::Read{..})if resource.read.is_none()&&!resource.write.as_ref().is_some_and(|pending|matches!(pending.work,Work::Connect))=>{
      let mut state=lock_direct(&direct.inner);
      if state.stream.is_none(){return Err(closed());}
      if !resource.mio_registered{
       if let Some(stream)=state.stream.as_mut(){
        #[cfg(not(target_os="linux"))]
        {
         direct.set_direct_enabled(false);
         if let Some(poller)=&direct.poller{poller.deregister(stream.tcp(),handle);}
        }
        self.poll.registry().register(stream.tcp(),resource.token,Interest::READABLE.add(Interest::WRITABLE))?;
        resource.mio_registered=true;
       }
      }
      state.reactor_read_busy=true;
      direct.sync_flags(&state);
      drop(state);
      resource.read=Some(pending);
     },
     (Socket::Tls(_),Work::Read{..})if resource.read.is_none()&&!resource.write.as_ref().is_some_and(|pending|matches!(pending.work,Work::Connect))=>resource.read=Some(pending),
     _=>return Err(invalid("wrong socket kind or operation direction already busy")),
    }
    if is_connect{self.connecting.insert(handle);}
    self.ids.insert(id,handle);self.track_deadline(id,deadline);if active{self.active_reads.insert(id);}self.queue(handle);
   },
  }Ok(())
 }
 /// Arm a controller-owned read until its packet arrives or the subscription is paused.
 pub fn active_read(&mut self,id:u64,request:Request)->io::Result<()> {
  if !matches!(request,Request::Read(..)|Request::ReadFrame(..)|Request::ReadFrame2(..)|Request::ReadLine(..)){
   return Err(invalid("unsupported active packet mode"));
  }
  self.submit_inner(id,request,None)
 }
 /// Return the unconsumed packet prefix to the stream when switching to passive reads.
 pub fn pause_read(&mut self,id:u64)->bool {
  let Some(&handle)=self.ids.get(&id) else{return false};
  let Some(resource)=self.resources.get_mut(&handle) else{return false};
  if resource.read.as_ref().is_none_or(|p| p.id != id) { return false; }
  let pending=resource.read.take().unwrap();
  let Work::Read{mode,bytes,..}=pending.work else{unreachable!()};
  match &resource.socket{
   Socket::Stream(direct)=>{
    let mut state=lock_direct(&direct.inner);
    state.reactor_read_busy=false;
    state.buffer.push_front_slice(&bytes);
    if let Mode::Frame{header,width,used,..}=mode {
     state.buffer.push_front_slice(&header[4-width..4-width+used]);
    }
    direct.sync_flags(&state);
   },
   _=>{
    resource.buffer.push_front_slice(&bytes);
    if let Mode::Frame{header,width,used,..}=mode {
     resource.buffer.push_front_slice(&header[4-width..4-width+used]);
    }
   }
  }
  self.untrack_deadline(id);self.ids.remove(&id);self.active_reads.remove(&id);
  true
 }
 /// Verify a socket is a connected stream with no outstanding read.
 pub fn can_start_read(&self,handle:u64)->bool{
  self.resources.get(&handle).is_some_and(|r|!matches!(r.socket,Socket::Listener(_)) && r.read.is_none()
    && !r.write.as_ref().is_some_and(|p|matches!(p.work,Work::Connect)))
 }
 /// Remove a resource and fail its pending operations. Returns false for a stale handle.
 pub fn close(&mut self,handle:u64)->bool{
  let Some(mut resource)=self.resources.remove(&handle)else{return false};self.tokens.remove(&resource.token);self.queued.remove(&handle);self.connecting.remove(&handle);
  if let Some(allocator)=&self.handle_allocator{
   allocator.release(handle);
  }else if self.handle_shard.is_some(){
   let local_slot=handle_local_slot(handle) as u32;
   if (local_slot as usize)<DIRECT_SLOT_OVERFLOW{self.free_slots.push(local_slot);}
  }
  if let Some(at)=resource.handshake.take(){self.handshakes.remove(&(at,handle));}
  Self::close_socket(self.poll.registry(),&mut resource.socket,resource.mio_registered);
  for pending in resource.accepts.into_iter().chain(resource.read).chain(resource.write).chain(resource.write_queue){self.done(pending.id,Err(closed()));}true
 }
 fn close_socket(registry:&mio::Registry,socket:&mut Socket,mio_registered:bool){
  match socket{
   Socket::Listener(listener)=>{listener.close_with_registry(registry,mio_registered);},
   Socket::Stream(direct)=>{
    let handle=direct.handle.load(Ordering::Acquire);
    direct.closed.store(true,Ordering::Release);
    direct.direct_enabled.store(false,Ordering::Release);
    direct.close_io_refs();
    direct.cancel_wheel_deadline(handle);
    {
     let mut state=lock_direct(&direct.inner);
     state.reactor_read_busy=false;
     state.reactor_write_busy=false;
     state.partial_write_pending=false;
     direct.sync_flags(&state);
     if let Some(mut stream)=state.stream.take(){
      if let Some(poller)=&direct.poller{poller.deregister(stream.tcp(),handle);}
      if mio_registered{let _=registry.deregister(stream.tcp());}
      let _=stream.shutdown(std::net::Shutdown::Both);
      drop(stream);
     }
    }
    let _=direct.wake_direct_reader(false,false);
    let _=direct.wake_direct_writer(false,false);
   },
   Socket::Tls(session)=>{let _=registry.deregister(session.tcp());},
  }
 }
 /// Explicit cancellation has no completion for its own ID; other pending
 /// directions of the retired stream receive a closed result.
 pub fn cancel(&mut self,id:u64)->bool{
  if self.pending_drain_ids.remove(&id){
   if let Some(index)=self.completed.iter().position(|completion|completion.id==id){
    let completion=self.completed.remove(index);
    if let Ok(Value::Handle(handle))=completion.result{self.close(handle);}
    return true;
   }
   if let Some(index)=self.accepted.iter().position(|(pending_id,_)|*pending_id==id){
    self.accepted.remove(index);
    return true;
   }
  }
  self.untrack_deadline(id);
  let Some(handle)=self.ids.remove(&id)else{return false;};self.active_reads.remove(&id);
  let Some(mut resource)=self.resources.remove(&handle)else{return false;};
  let mut removed=false;let mut stream=false;
  if let Some(index)=resource.accepts.iter().position(|pending|pending.id==id){resource.accepts.remove(index);removed=true;}
  if let Some(index)=resource.write_queue.iter().position(|pending|pending.id==id){resource.write_queue.remove(index);removed=true;}
  if resource.read.as_ref().is_some_and(|pending|pending.id==id){resource.read=None;removed=true;stream=true;}
  if resource.write.as_ref().is_some_and(|pending|pending.id==id){resource.write=None;removed=true;stream=true;}
  self.resources.insert(handle,resource);
  if !removed{return false;}
  // A cancelled read or write leaves the stream in an unknown position, so the
  // stream is closed instead of being handed back for a repeat.
  if stream{self.close(handle);}
  true
 }
 /// Service already-queued dirty handles immediately without waiting on poll.
 pub fn service_dirty(&mut self)->Vec<Completion>{
  for _ in 0..self.dirty.len().min(128){let Some(handle)=self.dirty.pop_front()else{break};self.queued.remove(&handle);self.service(handle);}
  std::mem::take(&mut self.completed)
 }
 /// Drive readiness and deadlines for one bounded turn, returning the available
 /// completions. Waits at most `timeout` when there is no immediate work.
 pub fn poll(&mut self,timeout:Duration)->io::Result<Vec<Completion>>{
  let now=Instant::now();
  // Retire stalled handshakes before anything else so a half-open connection
  // cannot hold a slot, an fd or a peer's patience indefinitely.
  while let Some(&(at,handle))=self.handshakes.first(){
   if at<=now{self.handshakes.pop_first();self.close(handle);}else{break;}
  }
  for handle in self.closed_queue.drain(){self.close(handle);}
  while let Some(&(at,id))=self.deadlines.first(){
   if at<=now{self.deadlines.pop_first();if self.cancel(id){self.done(id,Err(io::Error::new(io::ErrorKind::TimedOut,"socket deadline elapsed")));}}else{break;}
  }
  let connecting=!self.connecting.is_empty();
  let mut until=timeout;
  if let Some(&(at,_))=self.deadlines.first(){until=until.min(at.saturating_duration_since(now));}
  if let Some(&(at,_))=self.handshakes.first(){until=until.min(at.saturating_duration_since(now));}
  let until=if connecting{until.min(CONNECT_RETRY)}else{until};
  let skip_poll=self.completed.is_empty()&&self.accepted.is_empty()&&!self.dirty.is_empty()&&!connecting&&self.exchanges.active_count()==0&&self.dirty_streak<16;
  if skip_poll{
   self.dirty_streak+=1;
  }else{
   self.dirty_streak=0;
   let timeout=if self.completed.is_empty()&&self.accepted.is_empty()&&self.dirty.is_empty(){self.exchanges.wait_timeout(now,timeout.min(until))}else{Duration::ZERO};
   match self.poll.poll(&mut self.events,Some(timeout)){Ok(())=>{},Err(error)if error.kind()==io::ErrorKind::Interrupted=>self.events.clear(),Err(error)=>return Err(error)}
   self.exchanges.drive(self.poll.registry(),&self.events,&mut self.exchange_completions);
   self.ready_scratch.clear();for event in self.events.iter(){if let Some(&handle)=self.tokens.get(&event.token()){self.ready_scratch.push(handle);}}for idx in 0..self.ready_scratch.len(){
     let handle=self.ready_scratch[idx];
     if let Some(resource)=self.resources.get(&handle){
      if let Socket::Stream(direct)=&resource.socket{
       if direct.has_direct_reader(){
        let _=direct.wake_direct_reader(true,false);
        if resource.read.is_none()&&resource.write.is_none(){continue;}
       }
      }
     }
     self.queue(handle);
    }
  }
  // A connect that has not reported yet is retried on the next turn; blocking
  // on an edge that may never arrive would strand the caller.
  if connecting{
   let pending:Vec<u64>=self.connecting.iter().copied().collect();
   for handle in pending{self.queue(handle);}
  }
  for _ in 0..self.dirty.len().min(128){let Some(handle)=self.dirty.pop_front()else{break};self.queued.remove(&handle);self.service(handle);}
  {let out=std::mem::take(&mut self.completed);for done in &out{self.pending_drain_ids.remove(&done.id);}Ok(out)}
 }
 fn service(&mut self,handle:u64){
  if let Some(resource)=self.resources.get_mut(&handle){
   if let Socket::Stream(direct)=&mut resource.socket{
    if !resource.write.as_ref().is_some_and(|pending|matches!(pending.work,Work::Connect)){
     let mut done_buf:[Option<(u64,io::Result<Value>)>;2]=[None,None];
     let(again,fatal)={
      let mut state=lock_direct(&direct.inner);
      let mut res=if let DirectTcpState{stream:Some(stream),buffer,..}=&mut *state{
       service_io_fast(&mut done_buf,&mut resource.write,&mut resource.read,buffer,stream)
      }else{
       if let Some(pending)=resource.write.take(){done_buf[0]=Some((pending.id,Err(closed())));}
       if let Some(pending)=resource.read.take(){done_buf[1]=Some((pending.id,Err(closed())));}
       (false,true)
      };
      if !res.1&&resource.write.is_none(){
       if let Some(next)=resource.write_queue.pop_front(){
        resource.write=Some(next);
        res.0=true;
       }
      }
      state.reactor_write_busy=resource.write.is_some();
      state.reactor_read_busy=resource.read.is_some();
      direct.sync_flags(&state);
      res
     };
     for entry in done_buf.into_iter().flatten(){self.done(entry.0,entry.1);}
     if fatal{self.close(handle);}else if again{self.queue(handle);}
     return;
    }
   }
  }
  let Some(mut resource)=self.resources.remove(&handle)else{return};let mut again=false;let mut fatal=false;let mut handshake_done=false;
  match &mut resource.socket{
   Socket::Listener(listener)=>{
    let mut blocked=false;let tls=resource.tls.clone();
    for _ in 0..TURN_CALLS{
     let Some(pending)=resource.accepts.pop_front()else{break};
     if pending.deadline.is_some_and(|at|at<=Instant::now()){self.done(pending.id,Err(io::Error::new(io::ErrorKind::TimedOut,"accept deadline elapsed")));continue;}
     if self.slots.limit.is_some_and(|limit|self.slots.used.load(Ordering::Acquire)>=limit){self.done(pending.id,Err(io::Error::new(io::ErrorKind::WouldBlock,"socket capacity reached")));continue;}
     match listener.accept_via_reactor(){
      Ok((socket,_))=>{
       if self.defer_accept{
        self.untrack_deadline(pending.id);
        self.active_reads.remove(&pending.id);
        self.ids.remove(&pending.id);
        self.pending_drain_ids.insert(pending.id);self.accepted.push((pending.id,AcceptedStream{stream:socket,tls:tls.clone()}));
       }else{
        let result=accept_socket(self,socket,tls.as_ref());self.done(pending.id,result);
       }
      },
      Err(error)if error.kind()==io::ErrorKind::WouldBlock=>{resource.accepts.push_front(pending);blocked=true;break;},
      Err(error)if error.kind()==io::ErrorKind::Interrupted=>{resource.accepts.push_front(pending);},
      Err(error)=>self.done(pending.id,Err(error)),
     }
    }
    again=!blocked&&!resource.accepts.is_empty();
   },
   Socket::Stream(direct)=>{
    let mut state=lock_direct(&direct.inner);
    if resource.write.as_ref().is_some_and(|pending|matches!(pending.work,Work::Connect)){
     if let Some(pending)=resource.write.take(){
      let progress=if pending.deadline.is_some_and(|at|at<=Instant::now()){Err(io::Error::new(io::ErrorKind::TimedOut,"socket deadline elapsed"))}
      else if let Some(stream)=state.stream.as_mut(){connect_progress_stream(stream)}
      else{Err(closed())};
      match progress{
       Ok(Progress::Complete(_))=>{
        self.connecting.remove(&handle);
        direct.direct_enabled.store(true,Ordering::Release);
        if direct.poller.is_some()&&resource.mio_registered&&resource.read.is_none()&&resource.write_queue.is_empty(){
         if let Some(stream)=state.stream.as_mut(){
          let _=self.poll.registry().deregister(stream.tcp());
          #[cfg(not(target_os="linux"))]
          if let Some(poller)=&direct.poller{poller.register(stream.tcp(),handle);}
         }
         resource.mio_registered=false;
        }
        self.done(pending.id,Ok(Value::Handle(handle)));
       },
       Ok(progress)=>{again|=matches!(progress,Progress::More);resource.write=Some(pending);},
       Err(error)=>{self.connecting.remove(&handle);self.done(pending.id,Err(error));fatal=true;},
      }
     }
    }
    if !fatal{
     if let DirectTcpState{stream:Some(stream),buffer,..}=&mut *state{
      let(more,failed)=service_io(self,handle,&mut resource.write,&mut resource.read,buffer,stream);
      again|=more;fatal|=failed;
      if !fatal&&resource.write.is_none(){
       if let Some(next)=resource.write_queue.pop_front(){
        resource.write=Some(next);
        again=true;
       }
      }
     }else{
      if let Some(pending)=resource.write.take(){self.done(pending.id,Err(closed()));}
      if let Some(pending)=resource.read.take(){self.done(pending.id,Err(closed()));}
      fatal=true;
     }
    }
    state.reactor_write_busy=resource.write.is_some();
    state.reactor_read_busy=resource.read.is_some();
    direct.sync_flags(&state);
   },
   Socket::Tls(session)=>{
    // A client socket is still dialling while its write slot holds Connect:
    // the TLS session exists but nothing has been exchanged yet.
    if resource.write.as_ref().is_some_and(|pending|matches!(pending.work,Work::Connect)){
     if let Some(pending)=resource.write.take(){
      let progress=if pending.deadline.is_some_and(|at|at<=Instant::now()){Err(io::Error::new(io::ErrorKind::TimedOut,"socket deadline elapsed"))}else{
       match connect_progress(session.tcp()){
        // TCP is up, but "connected" would be a lie until the handshake is
        // done, so the handshake is driven to completion here. A certificate
        // or protocol failure therefore surfaces on connect, not on the first
        // write, and an idle client cannot be killed by the handshake window.
        Ok(Progress::Complete(_))=>match session.flush(){
         Ok(())=>if session.is_handshaking(){Ok(Progress::Blocked)}else{Ok(Progress::Complete(Value::Count(0)))},
         Err(error)if error.kind()==io::ErrorKind::Interrupted=>Ok(Progress::More),
         Err(error)if matches!(error.kind(),io::ErrorKind::WouldBlock|io::ErrorKind::NotConnected)=>Ok(Progress::Blocked),
         Err(error)=>Err(error),
        },
        other=>other,
       }
      };
      match progress{
       Ok(Progress::Complete(_))=>{self.connecting.remove(&handle);self.done(pending.id,Ok(Value::Handle(handle)));},
       Ok(progress)=>{again|=matches!(progress,Progress::More);resource.write=Some(pending);},
       Err(error)=>{self.connecting.remove(&handle);self.done(pending.id,Err(error));fatal=true;},
      }
     }
    }
    if !fatal&&session.is_handshaking()&&resource.write.is_none()&&resource.read.is_none(){
     match session.flush(){
      Ok(())=>{},
      Err(error) if error.kind()==io::ErrorKind::Interrupted=>{again=true;},
      Err(error) if matches!(error.kind(),io::ErrorKind::WouldBlock|io::ErrorKind::NotConnected)=>{},
      Err(_)=>{fatal=true;},
     }
    }
    if !fatal{
     let(more,failed)=service_io(self,handle,&mut resource.write,&mut resource.read,&mut resource.buffer,session);
     again|=more;fatal|=failed;
     if !fatal&&resource.write.is_none(){
      if let Some(next)=resource.write_queue.pop_front(){
       resource.write=Some(next);
       again=true;
      }
     }
    }
    handshake_done= !session.is_handshaking();
   },
  }
  // Once the handshake finished the window no longer applies: an idle
  // connection is the caller's business, not ours.
  if handshake_done{if let Some(at)=resource.handshake.take(){self.handshakes.remove(&(at,handle));}}
  self.resources.insert(handle,resource);
  if fatal{self.close(handle);}else if again{self.queue(handle);}
 }
}
fn connect_progress(stream:&mut TcpStream)->io::Result<Progress>{
 match stream.take_error(){
  Ok(Some(error))=>Err(error),Err(error)=>Err(error),
  Ok(None)=>match stream.peer_addr(){Ok(_)=>{let _=stream.set_nodelay(true);Ok(Progress::Complete(Value::Count(0)))},Err(error)if matches!(error.kind(),io::ErrorKind::WouldBlock|io::ErrorKind::NotConnected)=>Ok(Progress::Blocked),Err(error)=>Err(error)},
 }
}
fn accept_socket(reactor:&mut Reactor,socket:TcpStream,tls:Option<&Arc<ServerConfig>>)->io::Result<Value>{
 match tls{
  Some(config)=>cel_tls::accept(config,socket).map_err(io::Error::other).and_then(|session|reactor.insert(Socket::Tls(Box::new(session)),None)).map(Value::Handle),
  None=>reactor.insert(Socket::Stream(DirectTcp::new(socket,true,Arc::clone(&reactor.closed_queue),reactor.direct_poller.clone())),None).map(Value::Handle),
 }
}
fn service_io_fast<I:Read+Write>(done:&mut [Option<(u64,io::Result<Value>)>;2],write_slot:&mut Option<Pending>,read_slot:&mut Option<Pending>,buffer:&mut StreamBuf,io:&mut I)->(bool,bool){
 let mut again=false;let mut fatal=false;
 if write_slot.as_ref().is_some_and(|pending|matches!(pending.work,Work::Write{..}|Work::WriteVectored{..}|Work::WriteFrames{..})){
  let mut pending=write_slot.take().unwrap();
  let progress=if pending.deadline.is_some_and(|at|at<=Instant::now()){Err(io::Error::new(io::ErrorKind::TimedOut,"socket deadline elapsed"))}else{match &mut pending.work{
   Work::Write{bytes,offset,reported}=>if *offset==bytes.len(){
    match io.flush(){Ok(())=>Ok(Progress::Complete(Value::Count(*reported as u64))),Err(error)if error.kind()==io::ErrorKind::WouldBlock=>Ok(Progress::Blocked),Err(error)if error.kind()==io::ErrorKind::Interrupted=>Ok(Progress::More),Err(error)=>Err(error)}
   }else{write(io,bytes,offset,*reported)},
   Work::WriteVectored{chunks,chunk_idx,offset,reported}=>if *chunk_idx>=chunks.len(){
    match io.flush(){Ok(())=>Ok(Progress::Complete(Value::Count(*reported as u64))),Err(error)if error.kind()==io::ErrorKind::WouldBlock=>Ok(Progress::Blocked),Err(error)if error.kind()==io::ErrorKind::Interrupted=>Ok(Progress::More),Err(error)=>Err(error)}
   }else{write_vectored(io,chunks,chunk_idx,offset,*reported)},
   Work::WriteFrames{frames,headers,part_idx,offset,reported}=>if *part_idx>=frames.len()*2{
    match io.flush(){Ok(())=>Ok(Progress::Complete(Value::Count(*reported as u64))),Err(error)if error.kind()==io::ErrorKind::WouldBlock=>Ok(Progress::Blocked),Err(error)if error.kind()==io::ErrorKind::Interrupted=>Ok(Progress::More),Err(error)=>Err(error)}
   }else{write_frames(io,frames,headers,part_idx,offset,*reported)},
   _=>Err(invalid("unsupported write work on this socket")),
  }};
  match progress{
   Ok(Progress::Complete(value))=>done[0]=Some((pending.id,Ok(value))),
   Ok(progress)=>{again|=matches!(progress,Progress::More);*write_slot=Some(pending);},
   Err(error)=>{done[0]=Some((pending.id,Err(error)));fatal=true;},
  }
 }
 if !fatal{if let Some(mut pending)=read_slot.take(){
  let Work::Read{limit,mode,bytes}=&mut pending.work else{unreachable!()};
  let progress=if pending.deadline.is_some_and(|at|at<=Instant::now()){Err(io::Error::new(io::ErrorKind::TimedOut,"socket deadline elapsed"))}else{read(io,buffer,*limit,mode,bytes)};
  match progress{Ok(Progress::Complete(value))=>done[1]=Some((pending.id,Ok(value))),Ok(progress)=>{again|=matches!(progress,Progress::More);*read_slot=Some(pending);},Err(error)=>{done[1]=Some((pending.id,Err(error)));fatal=true;}}
 }}
 (again,fatal)
}
fn service_io<I:Read+Write>(reactor:&mut Reactor,_handle:u64,write_slot:&mut Option<Pending>,read_slot:&mut Option<Pending>,buffer:&mut StreamBuf,io:&mut I)->(bool,bool){
 let mut again=false;let mut fatal=false;
 // Connect is driven by the caller's own readiness check, never by the
 // read/write pump; taking it here would fail with "unsupported write work".
 if write_slot.as_ref().is_some_and(|pending|matches!(pending.work,Work::Write{..}|Work::WriteVectored{..}|Work::WriteFrames{..})){
  let mut pending=write_slot.take().unwrap();
  let progress=if pending.deadline.is_some_and(|at|at<=Instant::now()){Err(io::Error::new(io::ErrorKind::TimedOut,"socket deadline elapsed"))}else{match &mut pending.work{
   Work::Write{bytes,offset,reported}=>if *offset==bytes.len(){
    // The session accepted every plaintext byte; only the wire may lag, and a
    // blocked flush must stay pending instead of being reported as delivered.
    match io.flush(){Ok(())=>Ok(Progress::Complete(Value::Count(*reported as u64))),Err(error)if error.kind()==io::ErrorKind::WouldBlock=>Ok(Progress::Blocked),Err(error)if error.kind()==io::ErrorKind::Interrupted=>Ok(Progress::More),Err(error)=>Err(error)}
   }else{write(io,bytes,offset,*reported)},
   Work::WriteVectored{chunks,chunk_idx,offset,reported}=>if *chunk_idx>=chunks.len(){
    match io.flush(){Ok(())=>Ok(Progress::Complete(Value::Count(*reported as u64))),Err(error)if error.kind()==io::ErrorKind::WouldBlock=>Ok(Progress::Blocked),Err(error)if error.kind()==io::ErrorKind::Interrupted=>Ok(Progress::More),Err(error)=>Err(error)}
   }else{write_vectored(io,chunks,chunk_idx,offset,*reported)},
   Work::WriteFrames{frames,headers,part_idx,offset,reported}=>if *part_idx>=frames.len()*2{
    match io.flush(){Ok(())=>Ok(Progress::Complete(Value::Count(*reported as u64))),Err(error)if error.kind()==io::ErrorKind::WouldBlock=>Ok(Progress::Blocked),Err(error)if error.kind()==io::ErrorKind::Interrupted=>Ok(Progress::More),Err(error)=>Err(error)}
   }else{write_frames(io,frames,headers,part_idx,offset,*reported)},
   _=>Err(invalid("unsupported write work on this socket")),
  }};
  match progress{
   Ok(Progress::Complete(value))=>reactor.done(pending.id,Ok(value)),
   Ok(progress)=>{again|=matches!(progress,Progress::More);*write_slot=Some(pending);},
   Err(error)=>{reactor.done(pending.id,Err(error));fatal=true;},
  }
 }
 if !fatal{if let Some(mut pending)=read_slot.take(){
  let Work::Read{limit,mode,bytes}=&mut pending.work else{unreachable!()};
  let progress=if pending.deadline.is_some_and(|at|at<=Instant::now()){Err(io::Error::new(io::ErrorKind::TimedOut,"socket deadline elapsed"))}else{read(io,buffer,*limit,mode,bytes)};
  match progress{Ok(Progress::Complete(value))=>reactor.done(pending.id,Ok(value)),Ok(progress)=>{again|=matches!(progress,Progress::More);*read_slot=Some(pending);},Err(error)=>{reactor.done(pending.id,Err(error));fatal=true;}}
 }}
 (again,fatal)
}
fn write<W:Write>(stream:&mut W,bytes:&[u8],offset:&mut usize,reported:usize)->io::Result<Progress>{
 let start=*offset;
 for _ in 0..TURN_CALLS{
  if *offset==bytes.len(){
   return match stream.flush(){
    Ok(())=>Ok(Progress::Complete(Value::Count(reported as u64))),
    Err(error) if error.kind()==io::ErrorKind::WouldBlock=>Ok(Progress::Blocked),
    Err(error) if error.kind()==io::ErrorKind::Interrupted=>Ok(Progress::More),
    Err(error)=>Err(error),
   };
  }
  if *offset-start>=TURN_BYTES{return Ok(Progress::More);}
  let end=bytes.len().min(start+TURN_BYTES);
  match stream.write(&bytes[*offset..end]){Ok(0)=>return Err(io::Error::new(io::ErrorKind::WriteZero,"socket write returned zero")),Ok(count)=>*offset+=count,Err(error)if matches!(error.kind(),io::ErrorKind::WouldBlock|io::ErrorKind::NotConnected)=>return Ok(Progress::Blocked),Err(error)if error.kind()==io::ErrorKind::Interrupted=>{},Err(error)=>return Err(error)}
 }Ok(Progress::More)
}
fn write_vectored<W:Write>(stream:&mut W,chunks:&[Vec<u8>],chunk_idx:&mut usize,offset:&mut usize,reported:usize)->io::Result<Progress>{
 let mut written_this_turn=0usize;
 for _ in 0..TURN_CALLS{
  while *chunk_idx<chunks.len()&&*offset>=chunks[*chunk_idx].len(){
   *chunk_idx+=1;*offset=0;
  }
  if *chunk_idx>=chunks.len(){
   return match stream.flush(){
    Ok(())=>Ok(Progress::Complete(Value::Count(reported as u64))),
    Err(error) if error.kind()==io::ErrorKind::WouldBlock=>Ok(Progress::Blocked),
    Err(error) if error.kind()==io::ErrorKind::Interrupted=>Ok(Progress::More),
    Err(error)=>Err(error),
   };
  }
  if written_this_turn>=TURN_BYTES{return Ok(Progress::More);}
  let mut slices=[io::IoSlice::new(&[]);64];
  let mut count=0;
  let mut budget=TURN_BYTES-written_this_turn;
  for (i,chunk) in chunks[*chunk_idx..].iter().enumerate().take(64){
   let start=if i==0{*offset}else{0};
   if start>=chunk.len(){continue;}
   let take=(chunk.len()-start).min(budget);
   if take==0{break;}
   slices[count]=io::IoSlice::new(&chunk[start..start+take]);count+=1;
   budget-=take;
   if budget==0{break;}
  }
  match stream.write_vectored(&slices[..count]){
   Ok(0)=>return Err(io::Error::new(io::ErrorKind::WriteZero,"socket write returned zero")),
   Ok(mut count)=>{
    written_this_turn+=count;
    while count>0&&*chunk_idx<chunks.len(){
     let rem=chunks[*chunk_idx].len()-*offset;
     if count>=rem{count-=rem;*chunk_idx+=1;*offset=0;}
     else{*offset+=count;count=0;}
    }
   },
   Err(error)if matches!(error.kind(),io::ErrorKind::WouldBlock|io::ErrorKind::NotConnected)=>return Ok(Progress::Blocked),
   Err(error)if error.kind()==io::ErrorKind::Interrupted=>{},
   Err(error)=>return Err(error),
  }
 }Ok(Progress::More)
}
fn write_frames<W:Write>(stream:&mut W,frames:&[Arc<Vec<u8>>],headers:&[[u8;4]],part_idx:&mut usize,offset:&mut usize,reported:usize)->io::Result<Progress>{
 let total_parts=frames.len()*2;
 let part_slice=|idx:usize|->&[u8]{if idx.is_multiple_of(2){&headers[idx/2]}else{frames[idx/2].as_slice()}};
 let mut written_this_turn=0usize;
 for _ in 0..TURN_CALLS{
  while *part_idx<total_parts&&*offset>=part_slice(*part_idx).len(){
   *part_idx+=1;*offset=0;
  }
  if *part_idx>=total_parts{
   return match stream.flush(){
    Ok(())=>Ok(Progress::Complete(Value::Count(reported as u64))),
    Err(error) if error.kind()==io::ErrorKind::WouldBlock=>Ok(Progress::Blocked),
    Err(error) if error.kind()==io::ErrorKind::Interrupted=>Ok(Progress::More),
    Err(error)=>Err(error),
   };
  }
  if written_this_turn>=TURN_BYTES{return Ok(Progress::More);}
  let mut slices=[io::IoSlice::new(&[]);64];
  let mut count=0;
  let mut budget=TURN_BYTES-written_this_turn;
  for (i,idx) in (*part_idx..total_parts).enumerate().take(64){
   let chunk=part_slice(idx);
   let start=if i==0{*offset}else{0};
   if start>=chunk.len(){continue;}
   let take=(chunk.len()-start).min(budget);
   if take==0{break;}
   slices[count]=io::IoSlice::new(&chunk[start..start+take]);count+=1;
   budget-=take;
   if budget==0{break;}
  }
  match stream.write_vectored(&slices[..count]){
   Ok(0)=>return Err(io::Error::new(io::ErrorKind::WriteZero,"socket write returned zero")),
   Ok(mut count)=>{
    written_this_turn+=count;
    while count>0&&*part_idx<total_parts{
     let rem=part_slice(*part_idx).len()-*offset;
     if count>=rem{count-=rem;*part_idx+=1;*offset=0;}
     else{*offset+=count;count=0;}
    }
   },
   Err(error)if matches!(error.kind(),io::ErrorKind::WouldBlock|io::ErrorKind::NotConnected)=>return Ok(Progress::Blocked),
   Err(error)if error.kind()==io::ErrorKind::Interrupted=>{},
   Err(error)=>return Err(error),
  }
 }Ok(Progress::More)
}
fn read<R:Read>(stream:&mut R,buffer:&mut StreamBuf,limit:usize,mode:&mut Mode,bytes:&mut Vec<u8>)->io::Result<Progress>{
 if let Mode::Frames(count)=mode{return read_frames(stream,buffer,limit,*count);}
 let mut processed=0usize;
 loop{
  match &*mode{
   Mode::Raw|Mode::Exact if bytes.len()==limit=>return Ok(Progress::Complete(Value::Bytes(std::mem::take(bytes)))),
   Mode::Frame{length:Some(length),..}if bytes.len()==*length=>return Ok(Progress::Complete(Value::Frame(Some(std::mem::take(bytes))))),_=>{},
  }
  if processed>=TURN_BYTES{return Ok(Progress::More);}
  if buffer.is_empty(){match buffer.read_from(stream,8192){
   Ok(0)=>{
    let clean=bytes.is_empty()&&matches!(mode,Mode::Raw|Mode::Line|Mode::Until(_)|Mode::Frame{used:0,..});
    if !clean{return Err(io::Error::new(io::ErrorKind::UnexpectedEof,"EOF inside a framed or exact read"));}
    return Ok(Progress::Complete(if matches!(mode,Mode::Raw){Value::Bytes(vec![])}else{Value::Frame(None)}));
   },
   Ok(_)=>{},
   Err(error)if error.kind()==io::ErrorKind::WouldBlock=>{buffer.shrink_if_empty();return Ok(Progress::Blocked);},
   Err(error)if error.kind()==io::ErrorKind::Interrupted=>continue,
   Err(error)=>return Err(error),
  }}
  match &mut *mode{
   Mode::Frame{header,width,used,length}if length.is_none()=>{
    let count=(*width-*used).min(buffer.len()).min(TURN_BYTES-processed);
    let offset=4-*width+*used;
    header[offset..offset+count].copy_from_slice(&buffer.as_slice()[..count]);
    buffer.consume(count);
    *used+=count;processed+=count;
    if *used==*width{let size=u32::from_be_bytes(*header)as usize;if size>limit{return Err(io::Error::new(io::ErrorKind::InvalidData,"frame length exceeds max_bytes"));}*length=Some(size);}
   },
   Mode::Until(delimiter)=>{
    let count=buffer.len().min(TURN_BYTES-processed);let mut taken=0;
    while taken<count{
     let byte=buffer.pop_front().unwrap();bytes.push(byte);taken+=1;
     if bytes.len()>limit{return Err(io::Error::new(io::ErrorKind::InvalidData,"delimiter read exceeds max_bytes"));}
     if bytes.ends_with(&delimiter[..]){return Ok(Progress::Complete(Value::Frame(Some(std::mem::take(bytes)))));}
    }
    processed+=taken;
   },
   Mode::Line=>{
    let slice=buffer.as_slice();
    let newline=slice.iter().position(|byte|*byte==b'\n');let count=newline.unwrap_or(slice.len()).min(TURN_BYTES-processed);
    if bytes.len()+count>limit{return Err(io::Error::new(io::ErrorKind::InvalidData,"line exceeds max_bytes"));}
    bytes.extend_from_slice(&slice[..count]);buffer.consume(count);processed+=count;
    if newline==Some(count){buffer.consume(1);return Ok(Progress::Complete(Value::Frame(Some(std::mem::take(bytes)))));}
   },
   mode=>{
    let desired=match mode{Mode::Frame{length:Some(length),..}=>*length,_=>limit};
    let count=(desired-bytes.len()).min(buffer.len()).min(TURN_BYTES-processed);
    bytes.extend_from_slice(&buffer.as_slice()[..count]);buffer.consume(count);processed+=count;
    if matches!(mode,Mode::Raw){return Ok(Progress::Complete(Value::Bytes(std::mem::take(bytes))));}
   },
  }
 }
}
impl Drop for Reactor{
 fn drop(&mut self){
  let registry=self.poll.registry();
  for resource in self.resources.values_mut(){Self::close_socket(registry,&mut resource.socket,resource.mio_registered);}
 }
}
#[allow(clippy::type_complexity)]
fn read_frames_slab<R:Read>(stream:&mut R,buffer:&mut StreamBuf,limit:usize,max_frames:usize)->io::Result<Option<Option<(Arc<Vec<u8>>,Vec<(u32,u32)>)>>>{
 let mut read_bytes=0;
 loop{
  let base=buffer.pos;
  let slice=buffer.as_slice();
  let mut count=0usize;
  let mut total=0usize;
  let mut offset=0usize;
  while count<max_frames&&slice.len()-offset>=4{
   let size=u32::from_be_bytes([slice[offset],slice[offset+1],slice[offset+2],slice[offset+3]]) as usize;
   if size>limit&&count==0{return Err(io::Error::new(io::ErrorKind::InvalidData,"frame length exceeds max_bytes"));}
   if size>limit-total||size>slice.len()-offset-4{break;}
   offset+=4+size;
   total+=size;
   count+=1;
  }
  if count>0{
   let mut ranges=Vec::with_capacity(count);
   let mut pos=0usize;
   for _ in 0..count{
    let size=u32::from_be_bytes([slice[pos],slice[pos+1],slice[pos+2],slice[pos+3]]) as usize;
    let start=base.checked_add(pos).and_then(|v|v.checked_add(4))
     .and_then(|v|u32::try_from(v).ok())
     .ok_or_else(||io::Error::new(io::ErrorKind::InvalidData,"frame offset overflows u32"))?;
    let len=u32::try_from(size)
     .map_err(|_|io::Error::new(io::ErrorKind::InvalidData,"frame length overflows u32"))?;
    ranges.push((start,len));
    pos=pos.checked_add(4).and_then(|v|v.checked_add(size))
     .ok_or_else(||io::Error::new(io::ErrorKind::InvalidData,"frame cursor overflow"))?;
   }
   let backing=Arc::clone(buffer.data.as_ref().unwrap());
   buffer.consume(pos);
   return Ok(Some(Some((backing,ranges))));
  }
  if read_bytes>=TURN_BYTES{return Ok(None);}
  match buffer.read_from(stream,65536){
   Ok(0) if buffer.is_empty()=>return Ok(Some(None)),
   Ok(0)=>return Err(io::Error::new(io::ErrorKind::UnexpectedEof,"EOF inside a Packet4 message")),
   Ok(n)=>{read_bytes+=n;},
   Err(error) if error.kind()==io::ErrorKind::WouldBlock=>{buffer.shrink_if_empty();return Ok(None);},
   Err(error) if error.kind()==io::ErrorKind::Interrupted=>{},
   Err(error)=>return Err(error),
  }
 }
}
fn read_frames<R:Read>(stream:&mut R,buffer:&mut StreamBuf,limit:usize,max_frames:usize)->io::Result<Progress>{
 let mut read_bytes=0;
 loop{
  let mut frames=Vec::new();
  let mut total=0;
  while frames.len()<max_frames&&buffer.len()>=4{
   let slice=buffer.as_slice();
   let size=u32::from_be_bytes([slice[0],slice[1],slice[2],slice[3]]) as usize;
   if size>limit&&frames.is_empty(){return Err(io::Error::new(io::ErrorKind::InvalidData,"frame length exceeds max_bytes"));}
   if size>limit-total||size>slice.len()-4{break;}
   frames.push(slice[4..4+size].to_vec());
   buffer.consume(4+size);
   total+=size;
  }
  // Once a message is ready, leave an incomplete next frame in the stream
  // buffer. A batch never waits for its remaining slots to fill.
  if !frames.is_empty(){return Ok(Progress::Complete(Value::Frames(Some(frames))));}
  if read_bytes>=TURN_BYTES{return Ok(Progress::More);}
  match buffer.read_from(stream,65536){
   Ok(0) if buffer.is_empty()=>return Ok(Progress::Complete(Value::Frames(None))),
   Ok(0)=>return Err(io::Error::new(io::ErrorKind::UnexpectedEof,"EOF inside a Packet4 message")),
   Ok(count)=>{read_bytes+=count;},
   Err(error) if error.kind()==io::ErrorKind::WouldBlock=>{buffer.shrink_if_empty();return Ok(Progress::Blocked);},
   Err(error) if error.kind()==io::ErrorKind::Interrupted=>{},
   Err(error)=>return Err(error),
  }
 }
}
#[cfg(target_os = "linux")]
fn create_tuned_quic_udp_socket(addr: SocketAddr, reuse_port: bool) -> io::Result<std::net::UdpSocket> {
    use std::os::fd::FromRawFd;
    let domain = if addr.is_ipv4() { libc::AF_INET } else { libc::AF_INET6 };
    let fd = unsafe {
        libc::socket(
            domain,
            libc::SOCK_DGRAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            libc::IPPROTO_UDP,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let one: libc::c_int = 1;
    let buf_sz: libc::c_int = 4 * 1024 * 1024;
    unsafe {
        if addr.is_ipv6() {
            let zero: libc::c_int = 0;
            let _ = libc::setsockopt(
                fd,
                libc::IPPROTO_IPV6,
                libc::IPV6_V6ONLY,
                (&raw const zero).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
        if reuse_port {
            let _ = libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_REUSEADDR,
                (&raw const one).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
            let _ = libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_REUSEPORT,
                (&raw const one).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
        let _ = libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            (&raw const buf_sz).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
        let _ = libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&raw const buf_sz).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
    let rc = match addr {
        SocketAddr::V4(v4) => {
            let sin = libc::sockaddr_in {
                sin_family: libc::AF_INET as libc::sa_family_t,
                sin_port: v4.port().to_be(),
                sin_addr: libc::in_addr {
                    s_addr: u32::from_ne_bytes(v4.ip().octets()),
                },
                sin_zero: [0; 8],
            };
            unsafe {
                libc::bind(
                    fd,
                    (&raw const sin).cast(),
                    std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                )
            }
        }
        SocketAddr::V6(v6) => {
            let sin6 = libc::sockaddr_in6 {
                sin6_family: libc::AF_INET6 as libc::sa_family_t,
                sin6_port: v6.port().to_be(),
                sin6_flowinfo: v6.flowinfo(),
                sin6_addr: libc::in6_addr {
                    s6_addr: v6.ip().octets(),
                },
                sin6_scope_id: v6.scope_id(),
            };
            unsafe {
                libc::bind(
                    fd,
                    (&raw const sin6).cast(),
                    std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
                )
            }
        }
    };
    if rc != 0 {
        let err = io::Error::last_os_error();
        unsafe {
            let _ = libc::close(fd);
        }
        return Err(err);
    }
    Ok(unsafe { std::net::UdpSocket::from_raw_fd(fd) })
}

/// Bind one or more nonblocking QUIC UDP server sockets with enlarged kernel socket buffers
/// and Linux `SO_REUSEPORT` multi-queue fanout across worker threads.
pub fn bind_quic_udp_sockets(addr: SocketAddr, count: usize) -> io::Result<Vec<std::net::UdpSocket>> {
    let target = count.max(1);
    #[cfg(target_os = "linux")]
    {
        let use_reuse = target > 1;
        let first = create_tuned_quic_udp_socket(addr, use_reuse)?;
        let actual_addr = first.local_addr()?;
        let mut out = Vec::with_capacity(target);
        out.push(first);
        for _ in 1..target {
            match create_tuned_quic_udp_socket(actual_addr, true) {
                Ok(s) => out.push(s),
                Err(_) => break,
            }
        }
        Ok(out)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = target;
        let sock = std::net::UdpSocket::bind(addr)?;
        sock.set_nonblocking(true)?;
        Ok(vec![sock])
    }
}

/// Bind a nonblocking QUIC UDP client socket with enlarged kernel send/receive buffers.
pub fn bind_quic_client_udp_socket(addr: SocketAddr) -> io::Result<std::net::UdpSocket> {
    #[cfg(target_os = "linux")]
    {
        create_tuned_quic_udp_socket(addr, false)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let sock = std::net::UdpSocket::bind(addr)?;
        sock.set_nonblocking(true)?;
        Ok(sock)
    }
}

/// Query the effective kernel-granted `SO_RCVBUF` capacity (in payload-equivalent bytes)
/// for a bound UDP socket so QUIC connection flow-control windows never exceed the OS ceiling.
pub fn udp_effective_rcvbuf_bytes(sock: &std::net::UdpSocket) -> usize {
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let mut val: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                sock.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                (&raw mut val).cast(),
                &raw mut len,
            )
        };
        if rc == 0 && val > 0 {
            let raw = val as usize;
            // Linux doubles sk_rcvbuf to account for sk_buff metadata overhead.
            #[cfg(target_os = "linux")]
            {
                return (raw / 2).max(65_536);
            }
            #[cfg(not(target_os = "linux"))]
            {
                return raw.max(65_536);
            }
        }
    }
    let _ = sock;
    212_992
}

#[cfg(test)]
#[path="sockets_tests.rs"] mod tests;

#[cfg(test)]
mod btreeset_deadline_tests {
    use super::*;

    #[test]
    fn sockets_btreeset_deadlines_timeout_and_cancel_cleanup() {
        let mut reactor = Reactor::new(16, 32).unwrap();
        let listen_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let far = Instant::now() + Duration::from_secs(30);
        reactor.submit(1, Request::Listen(listen_addr), far).unwrap();
        let done = reactor.poll(Duration::from_millis(10)).unwrap();
        assert_eq!(done.len(), 1);
        let Value::Handle(listener) = done[0].result.as_ref().unwrap() else {
            panic!("expected listener handle");
        };
        let listener = *listener;

        let short_dl = Instant::now() + Duration::from_millis(20);
        reactor.submit(2, Request::Accept(listener), short_dl).unwrap();
        assert_eq!(reactor.deadlines.len(), 1);
        assert_eq!(reactor.op_deadlines.len(), 1);

        let mut timed_out = false;
        let stop_at = Instant::now() + Duration::from_secs(2);
        while Instant::now() < stop_at {
            for c in reactor.poll(Duration::from_millis(10)).unwrap() {
                if c.id == 2 {
                    assert_eq!(c.result.unwrap_err().kind(), io::ErrorKind::TimedOut);
                    timed_out = true;
                }
            }
            if timed_out {
                break;
            }
        }
        assert!(timed_out, "expected Accept deadline to expire");
        assert!(reactor.deadlines.is_empty(), "expired deadline must be removed from BTreeSet");
        assert!(reactor.op_deadlines.is_empty(), "expired deadline must be removed from op_deadlines");

        let long_dl = Instant::now() + Duration::from_secs(30);
        reactor.submit(3, Request::Accept(listener), long_dl).unwrap();
        assert_eq!(reactor.deadlines.len(), 1);
        assert_eq!(reactor.op_deadlines.len(), 1);
        assert!(reactor.cancel(3));
        assert!(reactor.deadlines.is_empty(), "cancelled op must be removed from BTreeSet");
        assert!(reactor.op_deadlines.is_empty(), "cancelled op must be removed from op_deadlines");

        reactor.submit(4, Request::Close(listener), far).unwrap();
        let _ = reactor.poll(Duration::from_millis(10)).unwrap();
        assert_eq!(reactor.resources(), 0);
    }

    #[test]
    fn sharded_direct_poller_100k_deadlines_o_expired() {
        let poller = DirectPoller::with_shards(8).unwrap();
        assert_eq!(poller.shard_count(), 8);
        let now = Instant::now();
        let past = now - Duration::from_millis(10);
        let future = now + Duration::from_secs(60);
        let mut cancel_handles = Vec::with_capacity(5);
        for h in 1u64..=100_000 {
            let dl = if h <= 15 { past } else { future };
            let raw = poller.schedule_deadline(h, dl);
            if (11..=15).contains(&h) {
                cancel_handles.push((h, raw));
            }
        }
        for (h, raw) in cancel_handles {
            poller.cancel_deadline(h, raw);
        }
        let t0 = Instant::now();
        let mut expired = Vec::new();
        for shard in 0..poller.shard_count() {
            poller.drain_expired_deadlines(shard, now, &mut expired);
        }
        let elapsed = t0.elapsed();
        expired.sort_unstable();
        assert_eq!(expired, (1u64..=10).collect::<Vec<_>>());
        assert!(
            elapsed < Duration::from_millis(50),
            "draining 10 expired out of 100k wheel deadlines took {elapsed:?}, expected O(expired)"
        );
    }

    #[test]
    fn stream_buf_zero_alloc_idle_and_shrink_on_empty() {
        let mut buf = StreamBuf::default();
        assert!(buf.data.is_none(), "idle StreamBuf must hold zero heap bytes");
        let mut cursor = std::io::Cursor::new(b"hello world".to_vec());
        let n = buf.read_from(&mut cursor, 4096).unwrap();
        assert_eq!(n, 11);
        assert_eq!(buf.as_slice(), b"hello world");
        assert!(
            buf.data.as_ref().unwrap().len() <= 4096,
            "small read must not force 64KiB allocation"
        );
        buf.consume(11);
        assert!(buf.is_empty());
        buf.shrink_if_empty();
        assert!(buf.data.is_none(), "empty StreamBuf must release backing memory on idle");
    }

    #[test]
    fn reactor_recycles_local_slots_with_monotonic_generation() {
        let mut reactor = Reactor::unbounded().unwrap().with_handle_shard(3);
        let far = Instant::now() + Duration::from_secs(30);
        let mut seen = HashSet::new();
        for i in 1u64..=200 {
            reactor.submit(i, Request::Listen("127.0.0.1:0".parse().unwrap()), far).unwrap();
            let completions = reactor.poll(Duration::from_millis(10)).unwrap();
            let handle = match completions.into_iter().find(|c| c.id == i).unwrap().result.unwrap() {
                Value::Handle(h) => h,
                other => panic!("expected Handle, got {other:?}"),
            };
            assert_eq!(handle_shard_index(handle), 3);
            assert_eq!(handle >> 60, 0, "high 4 tag bits must remain zero");
            let local_slot = handle_local_slot(handle);
            assert_eq!(local_slot, 0, "closed slot 0 must be recycled immediately");
            assert!(seen.insert(handle), "generation must prevent handle collision");
            assert!(reactor.close(handle));
        }
        assert_eq!(reactor.resources(), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn direct_tcp_lockfree_epollout_partial_write_and_resume() {
        use std::io::Read as _;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct WriteWakeFlag(AtomicBool);
        impl DirectReadHook for WriteWakeFlag {
            fn on_direct_read(&self, _: DirectReadTicket, _: bool, _: bool) {}
            fn on_direct_write(&self, _: DirectReadTicket, timed_out: bool, writable: bool) {
                if writable && !timed_out {
                    self.0.store(true, Ordering::Release);
                }
            }
        }

        let poller = Arc::new(DirectPoller::with_shards(2).unwrap());
        let mut reactor = Reactor::unbounded().unwrap().with_direct_poller(Arc::clone(&poller));
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = std_listener.local_addr().unwrap();
        let far = Instant::now() + Duration::from_secs(10);
        reactor.submit(1, Request::Connect(addr), far).unwrap();
        let (mut peer, _) = std_listener.accept().unwrap();
        let mut handle = 0u64;
        for _ in 0..100 {
            for c in reactor.poll(Duration::from_millis(5)).unwrap() {
                if c.id == 1 {
                    if let Ok(Value::Handle(h)) = c.result {
                        handle = h;
                    }
                }
            }
            if handle != 0 {
                break;
            }
        }
        assert_ne!(handle, 0);
        let direct = reactor.direct_tcp(handle).unwrap();
        direct.set_owner(77);

        let flag = Arc::new(WriteWakeFlag(AtomicBool::new(false)));
        let hook_ref: Arc<dyn DirectReadHook> = Arc::clone(&flag) as Arc<dyn DirectReadHook>;
        let payload = vec![0x5Au8; 4 * 1024 * 1024];
        let mut offset = 0usize;
        let mut saw_armed = false;
        let ticket = DirectReadTicket { invocation: 1, ordinal: 1 };

        while offset < payload.len() {
            match direct.try_write_or_arm(77, &payload, offset, payload.len(), ticket, || Arc::clone(&hook_ref), || Some(far)) {
                DirectWriteArm::Complete(total) => {
                    assert_eq!(total as usize, payload.len());
                    offset = payload.len();
                    break;
                }
                DirectWriteArm::More { written } => {
                    assert!(written > offset);
                    offset = written;
                }
                DirectWriteArm::Armed { written } => {
                    saw_armed = true;
                    offset = written;
                    break;
                }
                DirectWriteArm::Fallback { .. } => panic!("unexpected fallback during lock-free EPOLLOUT test"),
            }
        }
        assert!(saw_armed, "4 MiB loopback write without draining peer must arm EPOLLOUT");
        assert!(direct.has_direct_writer());

        // Drain peer on a background thread so kernel send buffer frees up and triggers EPOLLOUT.
        let expected_len = payload.len();
        let reader = std::thread::spawn(move || {
            let mut total = 0usize;
            let mut buf = vec![0u8; 65536];
            while total < expected_len {
                let n = peer.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                assert!(buf[..n].iter().all(|&b| b == 0x5A));
                total += n;
            }
            total
        });

        let stop = Instant::now() + Duration::from_secs(5);
        while offset < payload.len() && Instant::now() < stop {
            let mut evs = [std::mem::MaybeUninit::<DirectPollEvent>::uninit(); 16];
            let n = poller.poll_nonblocking_events_uninit(0, &mut evs);
            for slot in &evs[..n] {
                let ev = unsafe { slot.assume_init() };
                if ev.handle == handle && ev.writable {
                    direct.wake_direct_writer(true, false);
                }
            }
            if flag.0.swap(false, Ordering::AcqRel) {
                loop {
                    match direct.try_write_or_arm(77, &payload, offset, payload.len(), ticket, || Arc::clone(&hook_ref), || Some(far)) {
                        DirectWriteArm::Complete(total) => {
                            assert_eq!(total as usize, payload.len());
                            offset = payload.len();
                            break;
                        }
                        DirectWriteArm::More { written } => {
                            offset = written;
                        }
                        DirectWriteArm::Armed { written } => {
                            offset = written;
                            break;
                        }
                        DirectWriteArm::Fallback { .. } => panic!("unexpected fallback on resume"),
                    }
                }
            } else {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        assert_eq!(offset, payload.len(), "lock-free EPOLLOUT write must finish all 4 MiB");
        assert_eq!(reader.join().unwrap(), payload.len());
        assert!(reactor.close(handle));
    }

    #[cfg(target_os="linux")]
    #[test]
    fn direct_listener_accept_and_direct_connect_close_via_direct_poller() {
        use std::sync::atomic::AtomicUsize;
        struct CountingHook { reads: AtomicUsize, writes: AtomicUsize, timeouts: AtomicUsize }
        impl DirectReadHook for CountingHook {
            fn on_direct_read(&self, _t: DirectReadTicket, timed_out: bool, readable: bool) {
                if timed_out { self.timeouts.fetch_add(1, Ordering::AcqRel); }
                else if readable { self.reads.fetch_add(1, Ordering::AcqRel); }
            }
            fn on_direct_write(&self, _t: DirectReadTicket, timed_out: bool, writable: bool) {
                if timed_out { self.timeouts.fetch_add(1, Ordering::AcqRel); }
                else if writable { self.writes.fetch_add(1, Ordering::AcqRel); }
            }
        }
        let poller = Arc::new(DirectPoller::with_shards(2).unwrap());
        let alloc = HandleAllocator::new(0);
        let slots = SocketSlots::new(16);
        let mut reactor = Reactor::unbounded().unwrap()
            .with_shared_slots(slots.clone())
            .with_handle_allocator(0, Arc::clone(&alloc))
            .with_direct_poller(Arc::clone(&poller));
        let dl = Instant::now() + Duration::from_secs(5);
        reactor.submit(1, Request::Listen("127.0.0.1:0".parse().unwrap()), dl).unwrap();
        let comps = reactor.poll(Duration::from_millis(50)).unwrap();
        let Value::Handle(lh) = comps[0].result.as_ref().unwrap() else { panic!("expected listener handle") };
        let lh = *lh;
        reactor.submit(2, Request::LocalAddr(lh), dl).unwrap();
        let comps = reactor.poll(Duration::from_millis(50)).unwrap();
        let Value::Address(addr_str) = comps[0].result.as_ref().unwrap() else { panic!("expected local addr") };
        let addr: SocketAddr = addr_str.parse().unwrap();

        let listener = reactor.direct_listener(lh).expect("plain TCP listener should expose DirectListener");
        let accept_hook = Arc::new(CountingHook { reads: AtomicUsize::new(0), writes: AtomicUsize::new(0), timeouts: AtomicUsize::new(0) });
        let ah = Arc::clone(&accept_hook);
        match listener.try_accept_or_arm(10, Some(dl), DirectReadTicket { invocation: 1, ordinal: 1 }, move || ah) {
            DirectAcceptArm::Armed => {},
            _ => panic!("expected Armed on empty accept queue"),
        }
        let client_handle = alloc.alloc();
        let client_slot = slots.acquire().unwrap();
        let connect_hook = Arc::new(CountingHook { reads: AtomicUsize::new(0), writes: AtomicUsize::new(0), timeouts: AtomicUsize::new(0) });
        let ch = Arc::clone(&connect_hook);
        let client = match DirectTcp::start_direct_connect(addr, client_handle, 20, client_slot, Arc::clone(&poller), Some(dl), DirectReadTicket { invocation: 2, ordinal: 1 }, move || ch) {
            DirectConnectArm::Connected(d) => d,
            DirectConnectArm::Armed(d) => {
                let mut events = [std::mem::MaybeUninit::<DirectPollEvent>::uninit(); 32];
                let start = Instant::now();
                while connect_hook.writes.load(Ordering::Acquire) == 0 {
                    assert!(start.elapsed() < Duration::from_secs(2), "timed out waiting for connect EPOLLOUT");
                    let n = poller.poll_nonblocking_events_uninit(0, &mut events);
                    for s in &events[..n] {
                        let ev = unsafe { s.assume_init() };
                        if ev.handle == client_handle && ev.writable { let _ = d.wake_direct_writer(true, false); }
                        if ev.handle == lh && ev.readable { let _ = listener.wake_direct_acceptor(true, false); }
                    }
                    std::thread::yield_now();
                }
                match d.resume_direct_connect(Some(dl), DirectReadTicket { invocation: 2, ordinal: 1 }) {
                    DirectConnectResume::Connected => d,
                    _ => panic!("expected Connected after EPOLLOUT"),
                }
            }
            DirectConnectArm::Err(e) => panic!("direct connect failed: {e}"),
        };
        let mut events = [std::mem::MaybeUninit::<DirectPollEvent>::uninit(); 32];
        let start = Instant::now();
        while accept_hook.reads.load(Ordering::Acquire) == 0 {
            assert!(start.elapsed() < Duration::from_secs(2), "timed out waiting for accept EPOLLIN");
            let n = poller.poll_nonblocking_events_uninit(0, &mut events);
            for s in &events[..n] {
                let ev = unsafe { s.assume_init() };
                if ev.handle == lh && ev.readable { let _ = listener.wake_direct_acceptor(true, false); }
            }
            std::thread::yield_now();
        }
        let (accepted_stream, accepted_slot) = match listener.try_accept_or_arm(10, Some(dl), DirectReadTicket { invocation: 1, ordinal: 2 }, || Arc::clone(&accept_hook) as Arc<dyn DirectReadHook>) {
            DirectAcceptArm::Immediate(s, sl) => (s, sl),
            _ => panic!("expected Immediate accept after EPOLLIN"),
        };
        let server_handle = alloc.alloc();
        let server = DirectTcp::from_accepted_direct(accepted_stream, server_handle, 10, accepted_slot, Arc::clone(&poller));
        match client.try_write_or_arm(20, b"ping", 0, 4096, DirectReadTicket { invocation: 3, ordinal: 1 }, || Arc::clone(&connect_hook) as Arc<dyn DirectReadHook>, || Some(dl)) {
            DirectWriteArm::Complete(4) => {},
            _ => panic!("expected immediate write"),
        }
        let mut got = Vec::new();
        let start = Instant::now();
        while got.len() < 4 {
            assert!(start.elapsed() < Duration::from_secs(2));
            if let Some(chunk) = server.try_read_raw(10, 64, 0) { got.extend_from_slice(&chunk); }
            std::thread::yield_now();
        }
        assert_eq!(&got, b"ping");
        assert!(client.close_now());
        assert!(!client.close_now(), "close_now must be idempotent");
        assert!(server.close_now());
        alloc.release(client_handle);
        alloc.release(server_handle);
        assert!(reactor.close(lh));
    }

    #[test]
    fn direct_tcp_lockfree_read_exact_line_until_via_direct_poller() {
        use std::io::Write;
        use std::net::{TcpListener as StdListener, TcpStream as StdStream};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountHook(Arc<AtomicUsize>);
        impl DirectReadHook for CountHook {
            fn on_direct_read(&self, _ticket: DirectReadTicket, _timed_out: bool, readable: bool) {
                if readable {
                    self.0.fetch_add(1, Ordering::AcqRel);
                }
            }
        }

        let listener = StdListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let mut peer = StdStream::connect(addr).expect("connect");
        let (server_std, _) = listener.accept().expect("accept");
        server_std.set_nonblocking(true).expect("nonblocking");

        let poller = Arc::new(DirectPoller::new().expect("poller"));
        let closed_q = DirectClosedQueue::new();
        let mio_stream = mio::net::TcpStream::from_std(server_std);
        let direct = DirectTcp::new(mio_stream, true, closed_q, Some(Arc::clone(&poller)));
        let handle = 99u64;
        direct.handle.store(handle, Ordering::Release);
        direct.set_owner(7);
        {
            let mut guard = lock_direct(&direct.inner);
            poller.register(guard.stream.as_mut().unwrap().tcp(), handle);
        }
        let wakes = Arc::new(AtomicUsize::new(0));
        let hook_wakes = Arc::clone(&wakes);
        let deadline = Some(Instant::now() + Duration::from_secs(5));
        let poll_readable = |poller: &Arc<DirectPoller>, direct: &Arc<DirectTcp>| -> bool {
            let mut evs = [std::mem::MaybeUninit::<DirectPollEvent>::uninit(); 8];
            let n = poller.poll_nonblocking_events_uninit(0, &mut evs);
            let mut hit = false;
            for slot in &evs[..n] {
                let ev = unsafe { slot.assume_init() };
                if ev.handle == handle && ev.readable {
                    direct.wake_direct_reader(true, false);
                    hit = true;
                }
            }
            hit
        };

        // 1. Fragmented HTTP header via ReadUntil("\r\n\r\n") + coalesced body preserved for ReadExact!
        let mut buf = Vec::new();
        let until_mode = DirectReadMode::Until(b"\r\n\r\n".to_vec());
        let t1 = DirectReadTicket { invocation: 1, ordinal: 1 };
        assert!(matches!(
            direct.try_read_mode_or_arm(7, 4096, &until_mode, &mut buf, deadline, t1, || Arc::new(CountHook(Arc::clone(&hook_wakes)))),
            DirectModeReadArm::Armed
        ));
        peer.write_all(b"GET / HTTP/1.1\r\nHost: x").expect("write part1");
        let mut woke = false;
        for _ in 0..50 {
            if poll_readable(&poller, &direct) { woke = true; break; }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(woke, "DirectPoller should wake reader on part1");
        assert!(matches!(
            direct.try_read_mode_or_arm(7, 4096, &until_mode, &mut buf, deadline, t1, || Arc::new(CountHook(Arc::clone(&hook_wakes)))),
            DirectModeReadArm::Armed
        ));
        assert_eq!(buf, b"GET / HTTP/1.1\r\nHost: x");

        // Send rest of headers + 5-byte body + 1 line in one coalesced write!
        peer.write_all(b"\r\n\r\nBODY!hello\n").expect("write part2");
        woke = false;
        for _ in 0..50 {
            if poll_readable(&poller, &direct) { woke = true; break; }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(woke, "DirectPoller should wake reader on part2");
        match direct.try_read_mode_or_arm(7, 4096, &until_mode, &mut buf, deadline, t1, || Arc::new(CountHook(Arc::clone(&hook_wakes)))) {
            DirectModeReadArm::Complete(Some(hdr)) => assert_eq!(hdr, b"GET / HTTP/1.1\r\nHost: x\r\n\r\n"),
            _ => panic!("expected Complete(Some(header))"),
        }

        // 2. ReadExact(5) reads "BODY!" immediately from StreamBuf without losing "hello\n"!
        let mut body_buf = Vec::new();
        let t2 = DirectReadTicket { invocation: 1, ordinal: 2 };
        match direct.try_read_mode_or_arm(7, 5, &DirectReadMode::Exact, &mut body_buf, deadline, t2, || Arc::new(CountHook(Arc::clone(&hook_wakes)))) {
            DirectModeReadArm::Complete(Some(body)) => assert_eq!(body, b"BODY!"),
            _ => panic!("expected Complete(Some(BODY!))"),
        }

        // 3. ReadLine reads "hello" (stripping '\n') immediately from StreamBuf!
        let mut line_buf = Vec::new();
        let t3 = DirectReadTicket { invocation: 1, ordinal: 3 };
        match direct.try_read_mode_or_arm(7, 64, &DirectReadMode::Line, &mut line_buf, deadline, t3, || Arc::new(CountHook(Arc::clone(&hook_wakes)))) {
            DirectModeReadArm::Complete(Some(line)) => assert_eq!(line, b"hello"),
            _ => panic!("expected Complete(Some(hello))"),
        }

        // 4. Clean EOF on ReadLine returns Complete(None).
        drop(peer);
        let mut eof_buf = Vec::new();
        let t4 = DirectReadTicket { invocation: 1, ordinal: 4 };
        let mut got_eof = false;
        for _ in 0..50 {
            match direct.try_read_mode_or_arm(7, 64, &DirectReadMode::Line, &mut eof_buf, deadline, t4, || Arc::new(CountHook(Arc::clone(&hook_wakes)))) {
                DirectModeReadArm::Complete(None) => { got_eof = true; break; }
                DirectModeReadArm::Armed => {
                    let _ = poll_readable(&poller, &direct);
                    std::thread::sleep(Duration::from_millis(2));
                }
                _ => panic!("unexpected outcome on clean EOF"),
            }
        }
        assert!(got_eof, "ReadLine should return Complete(None) on clean EOF");
    }
    #[test]
    fn handle_allocator_lockfree_concurrent_alloc_release_no_collisions() {
        use std::collections::HashSet;
        use std::sync::{Arc, Barrier, Mutex};
        let alloc = HandleAllocator::new(3);
        let threads = 8usize;
        let iters = 15_000usize;
        let batch = 16usize;
        let barrier = Arc::new(Barrier::new(threads));
        let active_slots = Arc::new(Mutex::new(HashSet::<u32>::new()));
        let mut joins = Vec::with_capacity(threads);
        for _ in 0..threads {
            let alloc = Arc::clone(&alloc);
            let barrier = Arc::clone(&barrier);
            let active_slots = Arc::clone(&active_slots);
            joins.push(std::thread::spawn(move || {
                barrier.wait();
                let mut local = Vec::with_capacity(batch);
                let mut max_slot = 0u32;
                for _ in 0..(iters / batch) {
                    for _ in 0..batch {
                        let h = alloc.alloc();
                        assert_eq!(handle_shard_index(h), 3);
                        assert_ne!(h >> 32, 0);
                        assert_eq!(h >> 60, 0);
                        let slot = handle_local_slot(h) as u32;
                        max_slot = max_slot.max(slot);
                        assert!(active_slots.lock().unwrap().insert(slot), "duplicate live slot {slot}");
                        local.push((h, slot));
                    }
                    for (h, slot) in local.drain(..) {
                        assert!(active_slots.lock().unwrap().remove(&slot));
                        alloc.release(h);
                    }
                }
                max_slot
            }));
        }
        let mut global_max_slot = 0u32;
        for j in joins {
            global_max_slot = global_max_slot.max(j.join().unwrap());
        }
        assert!(active_slots.lock().unwrap().is_empty());
        // Slot reuse must keep max_slot bounded by concurrency, far below total ops (120,000).
        assert!(
            global_max_slot < (threads * batch * 4) as u32,
            "expected lock-free slot reuse, got max_slot={global_max_slot}"
        );

        // Verify 12-bit high-core shard tags (> 16, up to 4095) and >16-shard DirectPoller.
        let high_alloc = HandleAllocator::new(2047);
        let h_hi = high_alloc.alloc();
        assert_eq!(handle_shard_index(h_hi), 2047);
        assert_eq!(handle_local_slot(h_hi), 0);
        assert_eq!(h_hi >> 60, 0);
        high_alloc.release(h_hi);
        let poller32 = DirectPoller::with_shards(32).unwrap();
        assert_eq!(poller32.shard_count(), 32);
    }
}
